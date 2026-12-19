//! Local output files: checks before a job starts and atomic delivery after it.

use crate::error::{CfmpegError, Result};
use crate::parser::{Input, Output, Overwrite};
use console::style;
use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use tempfile::TempPath;
use uuid::Uuid;

/// Refuses outputs that ffmpeg itself would refuse to open, so that nothing is
/// uploaded or encoded for a result that cannot be written.
pub fn preflight(inputs: &[Input], outputs: &[Output], overwrite: Overwrite) -> Result<()> {
    // Resolved, so that another spelling of an input's path is recognised.
    let local_inputs: Vec<(usize, PathBuf)> = inputs
        .iter()
        .enumerate()
        .filter_map(|(index, input)| match input {
            Input::LocalFile { path, .. } => Some((index, path.canonicalize().ok()?)),
            Input::Special(_) | Input::Url(_) => None,
        })
        .collect();

    // Use one prefix for the whole preflight and retain the probes until
    // every name is checked. The filesystem resolves aliases, case and
    // Unicode equivalence exactly as it will for the actual destinations.
    let prefix = format!(".cf-try-{}-", &Uuid::new_v4().simple().to_string()[..8]);
    let mut probes = Vec::with_capacity(outputs.len());
    for output in outputs {
        let path = &output.path;
        let not_writable = |reason: String| CfmpegError::OutputNotWritable {
            path: path.display().to_string(),
            reason,
        };

        // The download would replace the input that the job was made from.
        if let Ok(resolved) = path.canonicalize() {
            if let Some((input_index, _)) =
                local_inputs.iter().find(|(_, input)| *input == resolved)
            {
                return Err(CfmpegError::OutputIsInput {
                    output: path.display().to_string(),
                    input_index: *input_index,
                });
            }
        }

        match std::fs::metadata(path) {
            Ok(metadata) if metadata.is_dir() => {
                return Err(not_writable("it is a directory".to_string()));
            }
            Ok(metadata) if !metadata.is_file() => {
                return Err(not_writable("it is not a regular file".to_string()));
            }
            Ok(_) if overwrite == Overwrite::Never => {
                return Err(CfmpegError::OutputExists(path.display().to_string()));
            }
            Ok(metadata) if metadata.permissions().readonly() => {
                return Err(not_writable("the existing file is read-only".to_string()));
            }
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {
                if overwrite == Overwrite::Never && path.symlink_metadata().is_ok() {
                    return Err(CfmpegError::OutputExists(path.display().to_string()));
                }
            }
            Err(error) => return Err(not_writable(error.to_string())),
        }

        let directory = directory_of(path);
        if !directory.is_dir() {
            return Err(not_writable(format!(
                "directory `{}` does not exist",
                directory.display()
            )));
        }

        let name = path
            .file_name()
            .ok_or_else(|| not_writable("it does not name a file".into()))?;
        let probe = tempfile::Builder::new()
            .prefix(&prefix)
            .rand_bytes(0)
            .suffix(name)
            .tempfile_in(directory)
            .map_err(|error| {
                if error.kind() == ErrorKind::AlreadyExists {
                    return not_writable("multiple outputs use this path".into());
                }
                not_writable(format!(
                    "directory `{}` is not writable ({error})",
                    directory.display()
                ))
            })?;
        probes.push(probe.into_temp_path());
    }

    Ok(())
}

/// An output that is still being written, kept next to its destination.
///
/// The temporary file is removed when the value is dropped, so a failed or
/// interrupted download leaves no partial file behind and never touches a file
/// that already exists at the destination.
pub struct PartialOutput {
    temp_path: TempPath,
    target: PathBuf,
}

impl PartialOutput {
    /// Creates an empty temporary file in the directory of `target`. The
    /// temporary name ends with the target's file name, extension included.
    pub fn create(target: &Path) -> Result<Self> {
        let not_writable = |reason: String| CfmpegError::OutputNotWritable {
            path: target.display().to_string(),
            reason,
        };
        let file_name = target
            .file_name()
            .ok_or_else(|| not_writable("it does not name a file".to_string()))?;

        let mut suffix = OsString::from("-");
        suffix.push(file_name);
        let temp_path = tempfile::Builder::new()
            .prefix(".cfmpeg-")
            .rand_bytes(8)
            .suffix(&suffix)
            // Use normal file creation permissions for new outputs.
            .make_in(directory_of(target), |path| std::fs::File::create_new(path))
            .map_err(|error| not_writable(error.to_string()))?
            .into_temp_path();

        Ok(Self {
            temp_path,
            target: target.to_path_buf(),
        })
    }

    /// Where the output is written until it is committed.
    pub fn path(&self) -> &Path {
        &self.temp_path
    }

    /// Publishes the finished file without a check-then-rename race under `-n`.
    pub fn commit(self, overwrite: Overwrite) -> Result<()> {
        if overwrite == Overwrite::Never {
            return self
                .temp_path
                .persist_noclobber(&self.target)
                .map_err(|error| {
                    if error.error.kind() == ErrorKind::AlreadyExists {
                        CfmpegError::OutputExists(self.target.display().to_string())
                    } else {
                        error.error.into()
                    }
                });
        }

        // A replaced file keeps its permissions, as it would when ffmpeg
        // overwrites it in place.
        match std::fs::metadata(&self.target) {
            Ok(existing) => std::fs::set_permissions(&self.temp_path, existing.permissions())?,
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        self.temp_path
            .persist(&self.target)
            .map_err(|error| error.error.into())
    }
}

fn directory_of(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        Some(_) | None => Path::new("."),
    }
}

/// Prints the completed local outputs and their available file sizes.
pub(super) fn print_completion(outputs: &[Output]) {
    eprintln!("  {} complete.", style("ok").green().bold());

    for line in local_output_summary_lines(outputs) {
        eprintln!("  {} {line}", style("->").cyan());
    }
}

fn local_output_summary_lines(outputs: &[Output]) -> Vec<String> {
    outputs
        .iter()
        .map(|output| {
            let size = std::fs::metadata(&output.path)
                .ok()
                .map(|metadata| format!(" ({})", format_file_size(metadata.len())))
                .unwrap_or_default();

            format!("{}{}", output.path.display(), size)
        })
        .collect()
}

fn format_file_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    const GIB: u64 = MIB * 1024;

    if bytes < KIB {
        format!("{bytes} B")
    } else if bytes < MIB {
        format!("{} KiB", bytes.div_ceil(KIB))
    } else if bytes < GIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    }
}

#[cfg(test)]
mod tests {
    use super::{format_file_size, local_output_summary_lines, preflight, PartialOutput};
    use crate::error::CfmpegError;
    use crate::parser::{Input, Output, Overwrite};
    use std::fs;
    use std::path::{Path, PathBuf};

    fn output(path: PathBuf) -> Output {
        Output {
            path,
            remote_name: "output_0.mp4".to_string(),
        }
    }

    #[test]
    fn preflight_refuses_an_output_that_is_also_an_input() {
        let directory = tempfile::tempdir().expect("temp dir");
        let media = directory.path().join("clip.mov");
        fs::write(&media, b"source").expect("input file");
        let inputs = [
            Input::Url("https://example.com/intro.mov".to_string()),
            Input::LocalFile {
                path: media.clone(),
                size: 6,
            },
        ];
        // Another spelling of the same file.
        let same_file = directory.path().join(".").join("clip.mov");

        let error = preflight(&inputs, &[output(same_file.clone())], Overwrite::Allowed)
            .expect_err("output is an input");

        assert_eq!(
            error.to_string(),
            format!(
                "Output {} same as Input #1 - exiting; ffmpeg cannot edit existing files in-place",
                same_file.display()
            )
        );
        assert!(preflight(
            &inputs,
            &[output(directory.path().join("clip-out.mov"))],
            Overwrite::Allowed
        )
        .is_ok());
        assert_eq!(fs::read(&media).expect("read input"), b"source");
    }

    fn entries(directory: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(directory)
            .expect("read dir")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }

    #[test]
    fn preflight_accepts_new_and_existing_files_when_overwriting() {
        let directory = tempfile::tempdir().expect("temp dir");
        let existing = directory.path().join("existing.mp4");
        fs::write(&existing, b"old").expect("existing file");

        preflight(
            &[],
            &[output(existing), output(directory.path().join("new.mp4"))],
            Overwrite::Allowed,
        )
        .expect("writable outputs");

        assert_eq!(entries(directory.path()), vec!["existing.mp4"]);
    }

    #[test]
    fn preflight_refuses_existing_file_like_ffmpeg_when_never_overwriting() {
        let directory = tempfile::tempdir().expect("temp dir");
        let existing = directory.path().join("out.mp4");
        fs::write(&existing, b"old").expect("existing file");

        let error =
            preflight(&[], &[output(existing.clone())], Overwrite::Never).expect_err("exists");

        assert_eq!(
            error.to_string(),
            format!("File '{}' already exists. Exiting.", existing.display())
        );
        assert!(preflight(
            &[],
            &[output(directory.path().join("new.mp4"))],
            Overwrite::Never
        )
        .is_ok());
    }

    #[test]
    fn preflight_refuses_duplicate_destinations_before_downloading() {
        let directory = tempfile::tempdir().unwrap();
        let subdir = directory.path().join("subdir");
        fs::create_dir(&subdir).unwrap();
        let outputs = [
            output(directory.path().join("out.mp4")),
            output(subdir.join("../out.mp4")),
        ];
        let error = preflight(&[], &outputs, Overwrite::Allowed).unwrap_err();
        assert!(error.to_string().contains("multiple outputs"));
        assert_eq!(entries(directory.path()), ["subdir"]);
    }

    #[test]
    fn preflight_respects_the_destinations_case_sensitivity() {
        let directory = tempfile::tempdir().unwrap();
        let lower = directory.path().join("out.mp4");
        let upper = directory.path().join("OUT.mp4");
        fs::write(&lower, b"original").unwrap();
        let distinct = !upper.exists();
        let result = preflight(
            &[],
            &[output(lower.clone()), output(upper)],
            Overwrite::Allowed,
        );
        assert_eq!(result.is_ok(), distinct);
        assert_eq!(fs::read(lower).unwrap(), b"original");
        assert_eq!(entries(directory.path()), ["out.mp4"]);
    }

    #[cfg(unix)]
    #[test]
    fn never_overwrite_preserves_a_dangling_symlink() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("out.mp4");
        let partial = PartialOutput::create(&target).unwrap();
        std::os::unix::fs::symlink("missing", &target).unwrap();
        assert!(matches!(
            preflight(&[], &[output(target.clone())], Overwrite::Never),
            Err(CfmpegError::OutputExists(_))
        ));
        assert!(matches!(
            partial.commit(Overwrite::Never),
            Err(CfmpegError::OutputExists(_))
        ));
        assert_eq!(fs::read_link(&target).unwrap(), Path::new("missing"));
        assert_eq!(entries(directory.path()), ["out.mp4"]);
    }

    #[test]
    fn preflight_refuses_missing_directory() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("missing").join("out.mp4");

        let error =
            preflight(&[], &[output(path)], Overwrite::Allowed).expect_err("missing directory");

        assert!(matches!(error, CfmpegError::OutputNotWritable { .. }));
        assert!(error.to_string().contains("does not exist"), "{error}");
    }

    #[test]
    fn preflight_refuses_directory_as_output() {
        let directory = tempfile::tempdir().expect("temp dir");

        let error = preflight(
            &[],
            &[output(directory.path().to_path_buf())],
            Overwrite::Allowed,
        )
        .expect_err("directory output");

        assert!(error.to_string().contains("it is a directory"), "{error}");
    }

    #[test]
    fn preflight_refuses_read_only_existing_file() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("locked.mp4");
        fs::write(&path, b"old").expect("existing file");
        let mut permissions = fs::metadata(&path).expect("metadata").permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&path, permissions).expect("read-only");

        let error =
            preflight(&[], &[output(path)], Overwrite::Allowed).expect_err("read-only output");

        assert!(error.to_string().contains("read-only"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn preflight_refuses_unwritable_directory() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("temp dir");
        let locked = directory.path().join("locked");
        fs::create_dir(&locked).expect("locked dir");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).expect("lock dir");

        let result = preflight(&[], &[output(locked.join("out.mp4"))], Overwrite::Allowed);

        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).expect("unlock dir");
        let error = result.expect_err("unwritable directory");
        assert!(error.to_string().contains("is not writable"), "{error}");
    }

    #[test]
    fn partial_output_replaces_destination_only_on_commit() {
        let directory = tempfile::tempdir().expect("temp dir");
        let target = directory.path().join("out.mp4");
        fs::write(&target, b"old").expect("existing file");

        let partial = PartialOutput::create(&target).expect("partial output");
        fs::write(partial.path(), b"new").expect("write partial");

        assert_eq!(partial.path().parent(), target.parent());
        assert_eq!(partial.path().extension(), target.extension());
        assert_eq!(fs::read(&target).expect("read target"), b"old");

        partial.commit(Overwrite::Allowed).expect("commit");

        assert_eq!(fs::read(&target).expect("read target"), b"new");
        assert_eq!(entries(directory.path()), vec!["out.mp4"]);
    }

    #[test]
    fn partial_output_is_removed_when_dropped() {
        let directory = tempfile::tempdir().expect("temp dir");
        let target = directory.path().join("out.mp4");
        fs::write(&target, b"old").expect("existing file");

        let partial = PartialOutput::create(&target).expect("partial output");
        fs::write(partial.path(), b"half").expect("write partial");
        drop(partial);

        assert_eq!(fs::read(&target).expect("read target"), b"old");
        assert_eq!(entries(directory.path()), vec!["out.mp4"]);
    }

    #[test]
    fn partial_output_never_replaces_a_file_that_appeared_meanwhile() {
        let directory = tempfile::tempdir().expect("temp dir");
        let target = directory.path().join("out.mp4");

        let partial = PartialOutput::create(&target).expect("partial output");
        fs::write(partial.path(), b"new").expect("write partial");
        fs::write(&target, b"appeared").expect("concurrent file");

        let error = partial.commit(Overwrite::Never).expect_err("exists");

        assert!(matches!(error, CfmpegError::OutputExists(_)));
        assert_eq!(fs::read(&target).expect("read target"), b"appeared");
        assert_eq!(entries(directory.path()), vec!["out.mp4"]);
    }

    #[test]
    fn formats_local_output_summary_with_file_size() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let output_path = temp_dir.path().join("output.mp4");
        std::fs::write(&output_path, vec![0u8; 207_820]).expect("write output");

        let lines = local_output_summary_lines(&[Output {
            path: output_path.clone(),
            remote_name: "output.mp4".to_string(),
        }]);

        assert_eq!(lines, vec![format!("{} (203 KiB)", output_path.display())]);
    }

    #[test]
    fn formats_local_output_summary_without_size_when_missing() {
        let lines = local_output_summary_lines(&[Output {
            path: PathBuf::from("/tmp/missing-cfmpeg-output.mp4"),
            remote_name: "output.mp4".to_string(),
        }]);

        assert_eq!(lines, vec!["/tmp/missing-cfmpeg-output.mp4".to_string()]);
    }

    #[test]
    fn formats_file_sizes_for_completion_output() {
        assert_eq!(format_file_size(512), "512 B");
        assert_eq!(format_file_size(1_025), "2 KiB");
        assert_eq!(format_file_size(2 * 1024 * 1024), "2.0 MiB");
    }
}
