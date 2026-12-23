//! Options and filters that depend on files beside the ffmpeg command.
//!
//! Only media inputs and declared subtitle files reach the worker.

use crate::error::{CfmpegError, Result};
use std::path::PathBuf;

#[derive(Debug)]
pub struct SubtitleFile {
    pub path: PathBuf,
    pub size: u64,
}

/// A filter option that names a local file.
struct FilterFile {
    filter: &'static str,
    /// Option names that hold the path.
    keys: &'static [&'static str],
    /// Whether the first unnamed argument is the path as well.
    first_argument: bool,
}

/// The filters whose listed options are always paths on the local machine.
const FILTER_FILES: &[FilterFile] = &[
    FilterFile {
        filter: "subtitles",
        keys: &["filename", "f", "fontsdir"],
        first_argument: true,
    },
    FilterFile {
        filter: "ass",
        keys: &["filename", "f", "fontsdir"],
        first_argument: true,
    },
    FilterFile {
        filter: "movie",
        keys: &["filename"],
        first_argument: true,
    },
    FilterFile {
        filter: "amovie",
        keys: &["filename"],
        first_argument: true,
    },
    FilterFile {
        filter: "lut3d",
        keys: &["file"],
        first_argument: true,
    },
    FilterFile {
        filter: "lut1d",
        keys: &["file"],
        first_argument: true,
    },
    FilterFile {
        filter: "drawtext",
        keys: &["fontfile", "textfile"],
        first_argument: true,
    },
    FilterFile {
        filter: "sofalizer",
        keys: &["sofa"],
        first_argument: true,
    },
    FilterFile {
        filter: "arnndn",
        keys: &["model", "m"],
        first_argument: true,
    },
    FilterFile {
        filter: "removelogo",
        keys: &["filename", "f"],
        first_argument: true,
    },
    FilterFile {
        filter: "sendcmd",
        keys: &["filename", "f"],
        first_argument: false,
    },
    FilterFile {
        filter: "asendcmd",
        keys: &["filename", "f"],
        first_argument: false,
    },
    FilterFile {
        filter: "curves",
        keys: &["psfile"],
        first_argument: false,
    },
];

/// Refuses an option that reads or writes a file the worker never exchanges.
///
/// `arg` is the option as written, `name` its bare name and `value` its
/// argument, when it takes one.
pub fn ensure_option_works_remotely(arg: &str, name: &str, value: Option<&str>) -> Result<()> {
    let reason = match name {
        "pass" | "passlogfile" => Some(
            "two-pass encoding keeps its statistics in a log file between two ffmpeg runs, and every remote job starts on an empty worker",
        ),
        "attach" => Some("it attaches a local file, which the worker never receives"),
        "fpre" | "pre" | "vpre" | "apre" | "spre" => {
            Some("it reads a local preset file, which the worker never receives")
        }
        "report" | "sdp_file" | "vstats" | "vstats_file" | "dump_attachment" | "stats_enc_pre"
        | "stats_enc_post" | "stats_mux_pre" | "print_graphs_file" => {
            Some("it writes a side file on the worker, and only the output files are returned")
        }
        "protocol_whitelist" | "protocol_blacklist" => {
            Some("the worker does not support custom protocol lists")
        }
        "progress" if value.is_some_and(|target| target.contains("://")) => {
            Some("the worker only accepts URLs as inputs, not as progress destinations")
        }
        "progress" if value.is_some_and(|target| target != "-" && !target.starts_with("pipe:")) =>
        {
            Some("it writes the progress to a file on the worker, and only the output files are returned")
        }
        _ => None,
    };

    if let Some(reason) = reason {
        return Err(CfmpegError::UnsupportedOption {
            option: arg.to_string(),
            reason: reason.to_string(),
        });
    }

    match (name, value) {
        ("vf" | "af" | "filter" | "filter_complex" | "lavfi", Some(graph)) => {
            ensure_graph_works_remotely(arg, graph)
        }
        _ => Ok(()),
    }
}

/// Refuses a filtergraph in which a filter reads a local file.
///
/// Only options that always hold a path count; a filter name inside a quoted
/// string or a label is not a filter.
pub fn ensure_graph_works_remotely(arg: &str, graph: &str) -> Result<()> {
    rewrite_graph(arg, graph, None).map(drop)
}

/// Rewrite only the remote copy, keeping labels and unrelated filters verbatim.
/// No files may be collected in audio filters or lavfi inputs.
pub fn rewrite_graph(
    arg: &str,
    graph: &str,
    mut files: Option<&mut Vec<SubtitleFile>>,
) -> Result<String> {
    let mut rewritten = String::new();
    let mut copied = 0;
    let mut offset = 0;
    for part in split_unquoted(graph, &[',', ';']) {
        let start = offset;
        offset += part.len() + 1;
        let mut filter = part.trim();
        // Input labels: `[0:v][logo]overlay`.
        while let Some((_, rest)) = filter
            .strip_prefix('[')
            .and_then(|labelled| labelled.split_once(']'))
        {
            filter = rest.trim_start();
        }
        let filter_start = start + part.trim_end().len() - filter.len();
        // Output labels follow the arguments: `scale=2:2[out]`.
        let filter = split_unquoted(filter, &['['])
            .first()
            .copied()
            .unwrap_or("");
        let (name, arguments) = filter.split_once('=').unwrap_or((filter, ""));
        // `drawtext@title` is the filter `drawtext` with an instance name.
        let name = name.split_once('@').map_or(name, |(name, _)| name).trim();

        if arguments.replace(['\'', '\\'], "").contains("://") {
            return Err(CfmpegError::UnsupportedOption {
                option: arg.to_string(),
                reason: format!("the worker cannot fetch a URL embedded in the `{name}` filter; declare it as a separate `-i` input"),
            });
        }
        let Some(known) = FILTER_FILES.iter().find(|known| known.filter == name) else {
            continue;
        };

        if let (Some(files), "subtitles" | "ass") = (files.as_deref_mut(), name) {
            let end = filter_start + filter.len();
            rewritten.push_str(&graph[copied..end - arguments.len()]);
            rewritten.push_str(&rewrite_subtitle(arg, arguments, files)?);
            copied = end;
            continue;
        }

        for (index, argument) in split_unquoted(arguments, &[':']).into_iter().enumerate() {
            let named = split_unquoted(argument, &['=']);
            let path = match named.as_slice() {
                [key, ..] if named.len() > 1 => known
                    .keys
                    .contains(&key.trim())
                    .then(|| argument[key.len() + 1..].trim()),
                [unnamed] => (index == 0 && known.first_argument).then_some(unnamed.trim()),
                _ => None,
            };
            let Some(path) = path.map(|path| path.replace(['\'', '\\'], "")) else {
                continue;
            };

            if !path.is_empty() {
                return Err(CfmpegError::UnsupportedOption {
                    option: arg.to_string(),
                    reason: format!(
                        "the `{name}` filter reads the local path `{path}`, which the worker never receives"
                    ),
                });
            }
        }
    }

    rewritten.push_str(&graph[copied..]);
    Ok(rewritten)
}

// FFmpeg first unquotes the graph, then splits and unquotes filter options.
fn unquote(text: &str) -> String {
    let mut result = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => result.extend(chars.by_ref().take_while(|&c| c != '\'')),
            '\\' => result.push(chars.next().unwrap_or('\\')),
            _ => result.push(c),
        }
    }
    result
}

fn rewrite_subtitle(arg: &str, arguments: &str, files: &mut Vec<SubtitleFile>) -> Result<String> {
    let error = |reason: String| CfmpegError::UnsupportedOption {
        option: arg.into(),
        reason,
    };
    let mut raw = split_unquoted(arguments, &[':']);
    let mut decoded = unquote(arguments);
    // Accept a single escaped colon as well as FFmpeg's double escaping.
    if raw.len() < split_unquoted(&decoded, &[':']).len() {
        decoded = arguments.to_owned();
    }
    let options = split_unquoted(&decoded, &[':']);
    let mut filename = None;
    for (index, option) in options.iter().enumerate() {
        let value = match option.split_once('=') {
            Some((key, value)) if matches!(key.trim(), "filename" | "f") => value,
            Some((key, _)) if key.trim() == "fontsdir" => {
                return Err(error("fontsdir is unavailable on the worker".into()))
            }
            Some(_) => continue,
            None if index == 0 => option,
            None if index == 1
                && !options[0].contains('=')
                && option
                    .split_once('x')
                    .is_some_and(|(w, h)| w.parse::<u32>().is_ok() && h.parse::<u32>().is_ok()) =>
            {
                continue
            }
            None => return Err(error(
                "use named subtitle options after the file; fontsdir is unavailable on the worker"
                    .into(),
            )),
        };
        if filename.replace((index, unquote(value.trim()))).is_some() {
            return Err(error(
                "each subtitle filter requires exactly one filename".into(),
            ));
        }
    }
    let (position, filename) = filename.ok_or_else(|| error("missing subtitle filename".into()))?;
    let path = PathBuf::from(&filename);
    let extension = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !matches!(extension.as_str(), "srt" | "ass" | "ssa" | "vtt") {
        return Err(error(
            "subtitle files must be .srt, .ass, .ssa or .vtt".into(),
        ));
    }
    let index = if let Some(index) = files.iter().position(|item| item.path == path) {
        index
    } else {
        if files.len() >= 10 {
            return Err(error("at most 10 subtitle files can be uploaded".into()));
        }
        let metadata = path
            .metadata()
            .map_err(|e| error(format!("cannot read subtitle file `{filename}`: {e}")))?;
        if !metadata.is_file() || !(1..=10 * 1024 * 1024).contains(&metadata.len()) {
            return Err(error(format!(
                "subtitle file `{filename}` must be a nonempty regular file of at most 10 MiB"
            )));
        }
        std::fs::File::open(&path)
            .map_err(|e| error(format!("cannot read subtitle file `{filename}`: {e}")))?;
        files.push(SubtitleFile {
            path,
            size: metadata.len(),
        });
        files.len() - 1
    };
    let key = options[position]
        .split_once('=')
        .map_or("", |(key, _)| &options[position][..=key.len()]);
    let placeholder = format!("{key}/tmp/cfmpeg/inputs/filter_{index}.{extension}");
    // Preserve quoting on style strings, including commas. A colon escaped
    // through both levels may have split the raw path into several pieces.
    let end = position + raw.len() - options.len();
    raw.splice(position..=end, [placeholder.as_str()]);
    Ok(raw.join(":"))
}

/// Splits at the separators that are neither inside single quotes nor escaped
/// with a backslash, the way ffmpeg tokenises filtergraphs.
fn split_unquoted<'a>(text: &'a str, separators: &[char]) -> Vec<&'a str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut quoted = false;
    let mut escaped = false;

    for (index, character) in text.char_indices() {
        if escaped {
            escaped = false;
        } else if !quoted && character == '\\' {
            escaped = true;
        } else if character == '\'' {
            quoted = !quoted;
        } else if !quoted && separators.contains(&character) {
            parts.push(&text[start..index]);
            start = index + character.len_utf8();
        }
    }
    parts.push(&text[start..]);

    parts
}

#[cfg(test)]
mod tests {
    use super::{ensure_graph_works_remotely, ensure_option_works_remotely, split_unquoted};
    use crate::error::CfmpegError;

    fn refusal(name: &str, value: Option<&str>) -> Option<String> {
        match ensure_option_works_remotely(&format!("-{name}"), name, value) {
            Ok(()) => None,
            Err(CfmpegError::UnsupportedOption { reason, .. }) => Some(reason),
            Err(error) => panic!("unexpected error for -{name}: {error}"),
        }
    }

    #[test]
    fn refuses_options_that_read_or_write_side_files() {
        for (name, value) in [
            ("pass", Some("1")),
            ("passlogfile", Some("stats")),
            ("attach", Some("font.ttf")),
            ("fpre", Some("fast.ffpreset")),
            ("pre", Some("fast")),
            ("vpre", Some("fast")),
            ("apre", Some("fast")),
            ("spre", Some("fast")),
            ("sdp_file", Some("stream.sdp")),
            ("vstats_file", Some("stats.log")),
            ("vstats", None),
            ("report", None),
            ("dump_attachment", Some("font.ttf")),
            ("stats_enc_pre", Some("enc.log")),
            ("progress", Some("progress.txt")),
            ("progress", Some("https://example.com/progress")),
            ("protocol_whitelist", Some("file")),
            ("protocol_blacklist", Some("file")),
            ("progress", Some("/tmp/progress.txt")),
        ] {
            assert!(refusal(name, value).is_some(), "-{name} {value:?}");
        }
    }

    #[test]
    fn names_the_option_and_suggests_local() {
        let error = ensure_option_works_remotely("-pass:v", "pass", Some("2")).expect_err("pass");

        assert_eq!(
            error.to_string(),
            "`-pass:v` is not supported for remote execution yet: two-pass encoding keeps its statistics in a log file between two ffmpeg runs, and every remote job starts on an empty worker; run this command with `--local`"
        );
    }

    #[test]
    fn accepts_options_without_side_files() {
        for (name, value) in [
            ("c", Some("libx264")),
            ("preset", Some("slow")),
            ("profile", Some("high")),
            ("stats", None),
            ("progress", Some("-")),
            ("progress", Some("pipe:1")),
            ("map_metadata", Some("0")),
            ("vf", Some("scale=1280:-2")),
        ] {
            assert_eq!(refusal(name, value), None, "-{name} {value:?}");
        }
    }

    #[test]
    fn refuses_filters_that_read_local_files_in_lavfi_inputs() {
        for (graph, filter, path) in [
            ("subtitles=subs.srt", "subtitles", "subs.srt"),
            (
                "subtitles=filename=subs.srt:force_style='FontSize=20'",
                "subtitles",
                "subs.srt",
            ),
            ("subtitles=f='my subs.ass'", "subtitles", "my subs.ass"),
            ("subtitles=in.mkv:fontsdir=fonts", "subtitles", "in.mkv"),
            ("ass=subs.ass", "ass", "subs.ass"),
            ("scale=1280:-2,subtitles=subs.srt", "subtitles", "subs.srt"),
            ("[0:v]subtitles=subs.srt[v]", "subtitles", "subs.srt"),
            (
                "movie=logo.png[wm];[0:v][wm]overlay=10:10",
                "movie",
                "logo.png",
            ),
            (
                "amovie=music.mp3:loop=0,asetpts=N/SR/TB",
                "amovie",
                "music.mp3",
            ),
            ("lut3d=grade.cube", "lut3d", "grade.cube"),
            (
                "lut3d=file=grade.cube:interp=tetrahedral",
                "lut3d",
                "grade.cube",
            ),
            ("lut3d='grade.cube'", "lut3d", "grade.cube"),
            ("lut1d=file=curve.cube", "lut1d", "curve.cube"),
            (
                "drawtext=fontfile=/Library/Fonts/Arial.ttf:text=hi",
                "drawtext",
                "/Library/Fonts/Arial.ttf",
            ),
            (
                "drawtext=text=credits:textfile=credits.txt",
                "drawtext",
                "credits.txt",
            ),
            ("drawtext@title=fontfile=a.ttf:text=hi", "drawtext", "a.ttf"),
            (
                "sofalizer=sofa=/hrtf/default.sofa",
                "sofalizer",
                "/hrtf/default.sofa",
            ),
            ("arnndn=m=speech.rnnn", "arnndn", "speech.rnnn"),
            ("arnndn=model=speech.rnnn", "arnndn", "speech.rnnn"),
            ("removelogo=logo-mask.png", "removelogo", "logo-mask.png"),
            ("sendcmd=f=commands.txt", "sendcmd", "commands.txt"),
            ("curves=psfile=grade.acv", "curves", "grade.acv"),
            (
                "[0:v]scale=640:-2[bg];[bg]subtitles=C\\:/subs/a.srt[out]",
                "subtitles",
                "C:/subs/a.srt",
            ),
        ] {
            let error = ensure_graph_works_remotely("-i", graph).expect_err(graph);

            assert_eq!(
                error.to_string(),
                format!(
                    "`-i` is not supported for remote execution yet: the `{filter}` filter reads the local path `{path}`, which the worker never receives; run this command with `--local`"
                ),
                "{graph}"
            );
        }
    }

    #[test]
    fn accepts_filters_that_only_mention_those_names() {
        for graph in [
            "scale=1280:-2",
            "scale=1280:-2,fps=30,format=yuv420p",
            // text and labels are not filters
            "drawtext=text='subtitles=subs.srt':font=Sans",
            "drawtext=font=Sans:text='movie=logo.png, lut3d=a.cube':fontsize=24",
            "[0:v]scale=2:2[movie];[movie][1:v]overlay[ass]",
            // the same filters without a file
            "lut3d",
            "lut3d=interp=trilinear",
            "curves=preset=vintage",
            "curves=vintage",
            "sendcmd=c='0.0 drawtext reinit text=hi'",
            "drawtext=text=hi:font=Sans:fontcolor=white",
            // other filters whose names contain a listed name
            "bass=g=3",
            "amix=inputs=2,asubboost",
            "lut3dx=file=a.cube",
            // escaped separators stay inside one argument
            "select='eq(n\\,0)',scale=640:-2",
            "drawtext=text=a\\:b\\,subtitles=c",
            "",
        ] {
            assert!(
                ensure_graph_works_remotely("-vf", graph).is_ok(),
                "{graph} should be accepted"
            );
        }
    }

    #[test]
    fn rejects_urls_embedded_in_file_filters() {
        let error = ensure_graph_works_remotely("-vf", r"movie=https\://example.com/logo.png[wm]")
            .unwrap_err();
        assert!(error.to_string().contains("separate `-i` input"));
    }

    #[test]
    fn checks_every_option_that_carries_a_filtergraph() {
        for name in ["vf", "af", "filter", "filter_complex", "lavfi"] {
            assert!(
                refusal(name, Some("[0:v]subtitles=subs.srt[v]")).is_some(),
                "-{name}"
            );
        }
        assert_eq!(
            refusal("metadata", Some("comment=subtitles=subs.srt")),
            None
        );
    }

    #[test]
    fn splits_outside_quotes_and_escapes_only() {
        assert_eq!(split_unquoted("a,b;c", &[',', ';']), vec!["a", "b", "c"]);
        assert_eq!(split_unquoted("a='b,c',d", &[',']), vec!["a='b,c'", "d"]);
        assert_eq!(split_unquoted("a\\,b,c", &[',']), vec!["a\\,b", "c"]);
        assert_eq!(split_unquoted("", &[',']), vec![""]);
    }
}
