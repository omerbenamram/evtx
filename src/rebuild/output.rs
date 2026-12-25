//! Publication of complete logs and reports on disk.

use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use same_file::Handle;
use serde::Serialize;
use tempfile::NamedTempFile;

use super::{
    CarveSlot, Input, LIMITS, Pending, Rebuild, RebuildError, RebuildErrorKind, RebuildReport,
    Sink, is_safe_file_name,
};

/// The name of the report that [`Rebuild::write_to`] writes into its directory.
pub const REPORT_FILE_NAME: &str = "rebuild-report.json";

/// What to do when an output file already exists.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum OnExisting {
    /// Fail, and leave the file as it was.
    #[default]
    Fail,
    /// Replace a regular file, unless it is one that [`OutputDir::protect`] names.
    /// Symbolic links and special files are never replaced. The target must be readable
    /// so the writer can confirm its identity. A protected path whose identity cannot
    /// be checked also prevents replacement, unless that path is missing.
    Replace,
}

/// A directory to write rebuilt files into, and what may happen to the files there.
///
/// Each file is written and synced under a temporary name ending in `.partial` in the
/// same directory. Its final name appears only when the file is complete. If the rebuild
/// fails, the temporary file is removed. Killing the process can leave a `.partial` file.
///
/// A new file never replaces a file that appeared during the write. With
/// [`OnExisting::Replace`], the identity of an existing target is checked again before
/// replacing it. Use a directory you control. Another writer could still change the target
/// between that check and the rename.
#[derive(Debug, Clone)]
pub struct OutputDir {
    path: PathBuf,
    on_existing: OnExisting,
    protected: Vec<PathBuf>,
    protect_stdin: bool,
}

impl OutputDir {
    /// Creates a description of the directory at `path`. The directory is created when the
    /// first file is written if it does not exist. Existing files are not replaced
    /// ([`OnExisting::Fail`]).
    pub fn new(path: impl Into<PathBuf>) -> Self {
        OutputDir {
            path: path.into(),
            on_existing: OnExisting::Fail,
            protected: Vec::new(),
            protect_stdin: false,
        }
    }

    /// Sets what to do when an output file already exists.
    pub fn on_existing(mut self, on_existing: OnExisting) -> Self {
        self.on_existing = on_existing;
        self
    }

    /// Adds files that are never replaced, under any of their names (a hard link, another
    /// spelling), such as the source of a carve. The files of inputs created with
    /// [`EvtxInput::from_path`](super::EvtxInput::from_path) and
    /// [`CarveInput::from_path`](super::CarveInput::from_path) are protected automatically.
    pub fn protect<P: Into<PathBuf>>(mut self, paths: impl IntoIterator<Item = P>) -> Self {
        self.protected.extend(paths.into_iter().map(Into::into));
        self
    }

    /// Never replaces the file on standard input either, when standard input is a file, as it is
    /// after `< log.evtx`. Use it when an input reads standard input: such an input has no path
    /// for [`OutputDir::protect`].
    pub fn protect_stdin(mut self) -> Self {
        self.protect_stdin = true;
        self
    }

    /// Returns the directory's path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Start a host application's report before reading its inputs.
    /// This checks the destination and creates a temporary file in the output directory.
    /// The final name appears only when [`PendingReport::write_json`] succeeds.
    ///
    /// # Errors
    ///
    /// Fails for an unsafe name, a conflict or an unwritable directory.
    pub fn prepare_report(&self, name: &str) -> io::Result<PendingReport<'_>> {
        std::fs::create_dir_all(&self.path)?;
        Publisher::new(self, &[]).prepare_report(name)
    }
}

/// A report staged by [`OutputDir::prepare_report`]. Dropping it discards the temporary file.
#[must_use = "call write_json to publish the report"]
pub struct PendingReport<'d> {
    publisher: Publisher<'d>,
    file: Pending<Publisher<'d>>,
}

impl std::fmt::Debug for PendingReport<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("PendingReport")
            .field(&self.file.target.path)
            .finish()
    }
}

impl PendingReport<'_> {
    /// Write pretty-printed JSON and return the path of the complete report.
    ///
    /// # Errors
    ///
    /// Fails if serialization or publication fails, including when another file
    /// has taken the report's name since it was prepared.
    pub fn write_json(mut self, value: &impl Serialize) -> io::Result<PathBuf> {
        {
            let mut writer = BufWriter::new(&mut self.file.writer);
            serde_json::to_writer_pretty(&mut writer, value)?;
            writer.write_all(b"\n")?;
            writer.flush()?;
        }
        let path = self.file.target.path.clone();
        self.publisher.commit(self.file)?;
        Ok(path)
    }
}

impl Rebuild<'_> {
    /// Writes the files into `dir`, which is created if it does not exist, and then the
    /// report, [`REPORT_FILE_NAME`]. Returns the report.
    ///
    /// The report's name is checked before any input is read. So a rebuild into a directory
    /// that already contains a report fails at once, unless `dir` allows replacing it.
    ///
    /// # Errors
    ///
    /// Fails if the directory or a file cannot be written, or if an input that was read once
    /// cannot be read again. The error contains the report of the files that are complete.
    /// That report is also written into the directory when that is possible.
    pub fn write_to(self, dir: &OutputDir) -> Result<RebuildReport, RebuildError> {
        let report_path = dir.path.join(REPORT_FILE_NAME);
        let mut save = self
            .publisher(dir)?
            .prepare_report(REPORT_FILE_NAME)
            .map_err(|source| {
                RebuildReport::default().failed(RebuildErrorKind::Write {
                    path: report_path.clone(),
                    source,
                })
            })?;
        let result = self.run(&mut save.publisher, LIMITS);
        let report = result.as_ref().unwrap_or_else(|err| &err.report);
        let written = save.write_json(report);
        // Preserve the original failure if the partial report could not be saved either.
        if let (Err(_), Err(err)) = (&result, &written) {
            log::warn!("rebuild: could not save {}: {err}", report_path.display());
        }
        let report = result?;
        if let Err(source) = written {
            return Err(report.failed(RebuildErrorKind::Write {
                path: report_path,
                source,
            }));
        }
        Ok(report)
    }

    /// Writes the same logs as [`Self::write_to`] and returns the report without writing
    /// [`REPORT_FILE_NAME`]. Use this when including the report in your own JSON file.
    ///
    /// Start your report with [`OutputDir::prepare_report`] before reading inputs.
    /// Pass any source paths to [`OutputDir::protect`] for the separate JSON write.
    ///
    /// # Errors
    ///
    /// Fails if the directory or a log cannot be written, or an input cannot be read again.
    /// [`RebuildError::report`] contains the error and the files that are complete.
    ///
    /// ```no_run
    /// use evtx::rebuild::{EvtxInput, OutputDir, Rebuild};
    ///
    /// let dir = OutputDir::new("out").protect(["input.evtx"]);
    /// let save = dir.prepare_report("summary.json")?;
    /// let result = Rebuild::new()
    ///     .evtx(EvtxInput::from_path("input.evtx"))
    ///     .write_logs_to(&dir);
    /// let report = result.as_ref().unwrap_or_else(|err| &err.report);
    /// let saved = save.write_json(&serde_json::json!({"rebuild": report}));
    /// result?;
    /// saved?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn write_logs_to(self, dir: &OutputDir) -> Result<RebuildReport, RebuildError> {
        let mut publisher = self.publisher(dir).map_err(|mut err| {
            // Host reports can already refer to these inputs by index.
            err.report.inputs = self.inputs.iter().map(Input::report).collect();
            err
        })?;
        self.run(&mut publisher, LIMITS)
    }

    fn publisher<'d>(&self, dir: &'d OutputDir) -> Result<Publisher<'d>, RebuildError> {
        std::fs::create_dir_all(&dir.path).map_err(|source| {
            RebuildReport::default().failed(RebuildErrorKind::CreateDir {
                path: dir.path.clone(),
                source,
            })
        })?;
        Ok(Publisher::new(dir, &self.inputs))
    }
}

// A rebuild may have thousands of inputs. On Unix, keep their identities without
// holding a descriptor for each. Windows file IDs require the handles to stay open.
#[cfg(unix)]
type FileId = (u64, u64);

#[cfg(not(unix))]
type FileId = Handle;

#[cfg(unix)]
fn file_id(path: &Path) -> io::Result<FileId> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path)?;
    Ok((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn file_id(path: &Path) -> io::Result<FileId> {
    Handle::from_path(path)
}

/// The identity of what standard input is. For a pipe or a terminal, it is that of no file.
fn stdin_id() -> Option<FileId> {
    let stdin = Handle::stdin().ok()?;
    #[cfg(unix)]
    {
        Some((stdin.dev(), stdin.ino()))
    }
    #[cfg(not(unix))]
    {
        Some(stdin)
    }
}

/// The existing target, if any, is the only file this write may replace.
struct Destination {
    path: PathBuf,
    // Hold the old target open so its inode cannot be reused during the write.
    replace: Option<Handle>,
}

struct Publisher<'d> {
    dir: &'d OutputDir,
    protected: Vec<(PathBuf, Option<FileId>)>,
    /// What standard input is, when the directory protects it.
    stdin: Option<FileId>,
}

impl<'d> Publisher<'d> {
    fn new(dir: &'d OutputDir, inputs: &[Input<'_>]) -> Self {
        let replaces = dir.on_existing == OnExisting::Replace;
        let stdin = if replaces && dir.protect_stdin {
            stdin_id()
        } else {
            None
        };
        let protected = match dir.on_existing {
            OnExisting::Fail => Vec::new(),
            OnExisting::Replace => dir
                .protected
                .iter()
                .chain(inputs.iter().filter_map(|input| match input {
                    Input::Evtx(input) => input.path.as_ref(),
                    Input::Carve(input) => match &input.carve {
                        CarveSlot::Path(path) => Some(path),
                        _ => None,
                    },
                }))
                .map(|path| (path.clone(), file_id(path).ok()))
                .collect(),
        };
        Self {
            dir,
            protected,
            stdin,
        }
    }

    fn check_destination(&self, name: &str) -> io::Result<Destination> {
        if !is_safe_file_name(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("`{name}` is not a safe file name"),
            ));
        }
        let path = self.path(name);
        let replace = self.replacement(&path)?;
        Ok(Destination { path, replace })
    }

    /// Check aliases against the original input identities, even if a source has moved.
    fn replacement(&self, target: &Path) -> io::Result<Option<Handle>> {
        match std::fs::symlink_metadata(target) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
            Ok(meta) if self.dir.on_existing == OnExisting::Fail || !meta.is_file() => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{} exists already", target.display()),
                ));
            }
            Ok(_) => {}
        }
        let file = Handle::from_path(target)?;
        #[cfg(unix)]
        let id = &(file.dev(), file.ino());
        #[cfg(not(unix))]
        let id = &file;
        if self.stdin.as_ref() == Some(id) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "{} is the file on standard input, which may not be replaced",
                    target.display()
                ),
            ));
        }
        for (path, protected) in &self.protected {
            let same = match protected {
                Some(original) => original == id,
                // A missing input need not stop a rebuild. Check again before replacing.
                None => match file_id(path) {
                    Ok(found) => found == *id,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => false,
                    Err(err) => {
                        return Err(io::Error::new(
                            err.kind(),
                            format!("cannot check protected input {}: {err}", path.display()),
                        ));
                    }
                },
            };
            if same || path == target {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "{} is {}, which may not be replaced",
                        target.display(),
                        path.display()
                    ),
                ));
            }
        }
        Ok(Some(file))
    }

    fn prepare_report(mut self, name: &str) -> io::Result<PendingReport<'d>> {
        let file = self.begin(name)?;
        Ok(PendingReport {
            publisher: self,
            file,
        })
    }
}

impl Sink for Publisher<'_> {
    type Writer = NamedTempFile;
    type Target = Destination;

    fn begin(&mut self, name: &str) -> io::Result<Pending<Self>> {
        let target = self.check_destination(name)?;
        let mut temp = tempfile::Builder::new();
        temp.prefix("evtx-").suffix(".partial");
        #[cfg(unix)]
        {
            // As with File::create, let the caller's umask set the final permissions.
            use std::os::unix::fs::PermissionsExt;
            temp.permissions(std::fs::Permissions::from_mode(0o666));
        }
        let writer = temp.tempfile_in(&self.dir.path)?;
        Ok(Pending { writer, target })
    }

    fn commit(&mut self, file: Pending<Self>) -> io::Result<()> {
        let Pending {
            mut writer,
            target: Destination { path, replace },
        } = file;
        writer.flush()?;
        writer.as_file().sync_all()?;
        if let Some(old) = replace {
            if self.replacement(&path)?.as_ref() != Some(&old) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{} changed while the file was written", path.display()),
                ));
            }
            // On Windows the identity holds an open handle.
            drop(old);
            writer.persist(path)?;
        } else {
            writer.persist_noclobber(path)?;
        }
        Ok(())
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path.join(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rebuild::EvtxInput;

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_staged_file_that_fails_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let out = OutputDir::new(dir.path());
        let mut publisher = Publisher::new(&out, &[]);
        let mut file = publisher.begin("a.evtx").unwrap();
        // A crash here may leave a temporary file, never an empty log.
        let names = names_in(dir.path());
        assert_eq!(names.len(), 1);
        assert!(names[0].ends_with(".partial"));
        assert!(!dir.path().join("a.evtx").exists());
        file.writer.write_all(b"half").unwrap();
        drop(file);
        assert!(names_in(dir.path()).is_empty());
    }

    #[test]
    fn a_staged_file_is_not_begun_over_an_existing_one() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.evtx"), b"theirs").unwrap();
        let out = OutputDir::new(dir.path());
        let mut publisher = Publisher::new(&out, &[]);
        let err = publisher.begin("a.evtx").err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(names_in(dir.path()), ["a.evtx"]);

        let out = out.on_existing(OnExisting::Replace);
        let mut publisher = Publisher::new(&out, &[]);
        let mut file = publisher.begin("a.evtx").unwrap();
        file.writer.write_all(b"new").unwrap();
        // The file replaced is there until the new one is complete.
        assert_eq!(std::fs::read(dir.path().join("a.evtx")).unwrap(), b"theirs");
        publisher.commit(file).unwrap();
        assert_eq!(std::fs::read(dir.path().join("a.evtx")).unwrap(), b"new");
        assert_eq!(names_in(dir.path()), ["a.evtx"]);
    }

    #[test]
    fn a_staged_file_does_not_replace_a_file_that_appeared_during_the_write() {
        for policy in [OnExisting::Fail, OnExisting::Replace] {
            let dir = tempfile::tempdir().unwrap();
            let out = OutputDir::new(dir.path()).on_existing(policy);
            let mut publisher = Publisher::new(&out, &[]);
            let mut file = publisher.begin("a.evtx").unwrap();
            file.writer.write_all(b"new").unwrap();
            let target = dir.path().join("a.evtx");
            std::fs::write(&target, b"theirs").unwrap();
            let err = publisher.commit(file).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(std::fs::read(target).unwrap(), b"theirs");
            assert_eq!(names_in(dir.path()), ["a.evtx"]);
        }
    }

    #[test]
    fn a_replacement_still_checks_the_target_after_writing() {
        for protect in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let input = dir.path().join("input.evtx");
            let target = dir.path().join("a.evtx");
            std::fs::write(&input, b"theirs").unwrap();
            std::fs::write(&target, b"old").unwrap();
            let out = OutputDir::new(dir.path())
                .on_existing(OnExisting::Replace)
                .protect(protect.then_some(&input));
            let mut publisher = Publisher::new(&out, &[]);
            let file = publisher.begin("a.evtx").unwrap();
            std::fs::rename(&target, dir.path().join("old")).unwrap();
            std::fs::hard_link(&input, &target).unwrap();
            let err = publisher.commit(file).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(std::fs::read(target).unwrap(), b"theirs");
            assert_eq!(names_in(dir.path()), ["a.evtx", "input.evtx", "old"]);
        }
    }

    #[cfg(unix)]
    #[test]
    fn replacing_a_file_rejects_symbolic_links_and_reused_names() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input");
        let target = dir.path().join("report.json");
        let out = OutputDir::new(dir.path()).on_existing(OnExisting::Replace);
        std::os::unix::fs::symlink(&input, &target).unwrap();
        assert!(out.prepare_report("report.json").is_err());
        std::fs::write(&input, b"original").unwrap();
        assert!(out.prepare_report("report.json").is_err());
        assert!(target.is_symlink());
        assert_eq!(std::fs::read(&input).unwrap(), b"original");
        std::fs::remove_file(&target).unwrap();

        std::fs::write(&target, b"old").unwrap();
        let mut publisher = Publisher::new(&out, &[]);
        let file = publisher.begin("report.json").unwrap();
        std::fs::remove_file(&target).unwrap();
        std::fs::write(&target, b"other").unwrap();
        let err = publisher.commit(file).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(target).unwrap(), b"other");
        assert_eq!(names_in(dir.path()), ["input", "report.json"]);
    }

    #[test]
    fn a_protected_file_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.evtx");
        std::fs::write(&input, b"evidence").unwrap();
        std::fs::hard_link(&input, dir.path().join("a.evtx")).unwrap();
        let out = OutputDir::new(dir.path())
            .on_existing(OnExisting::Replace)
            .protect([&input]);
        let mut publisher = Publisher::new(&out, &[]);
        assert!(publisher.begin("a.evtx").is_err());
        let file = publisher.begin("b.evtx").unwrap();
        publisher.commit(file).unwrap();
        // An input given by its path is protected as well.
        let out = OutputDir::new(dir.path()).on_existing(OnExisting::Replace);
        let mut publisher = Rebuild::new()
            .evtx(EvtxInput::from_path(&input))
            .publisher(&out)
            .unwrap();
        assert!(publisher.begin("a.evtx").is_err());
        assert_eq!(std::fs::read(&input).unwrap(), b"evidence");
        assert_eq!(names_in(dir.path()), ["a.evtx", "b.evtx", "input.evtx"]);
    }
}
