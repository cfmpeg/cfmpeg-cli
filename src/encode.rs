//! Encode command workflow, from flag and config resolution through output delivery.

use crate::api::{
    ApiClient, CompleteIngestRequest, CompletedMultipartUpload, CreateJobRequest,
    CreateJobResponse, IngestMode, InputSource, JobExecution, JobFilterFile, JobInput,
    JobOutputResponse, JobStatus, OutputDeliveryMode, OutputDeliveryRequest, StartJobRequest,
    UploadMethod,
};
use crate::config::Config;
use crate::error::{CfmpegError, Result};
use crate::interrupt::Interrupts;
use crate::parser::{self, Input, ParsedCommand};
use crate::remote::RemoteExecutionOptions;
use crate::{download, fallback, job, local_output, segmented_upload, stream, transfer, upload};
use console::style;
use futures::{FutureExt, StreamExt, TryStreamExt};
use reqwest::Client;
use std::cell::Cell;

/// cfmpeg's own flags for an encode run.
#[derive(Default)]
pub(super) struct EncodeOptions {
    pub(super) force_local: bool,
    pub(super) no_download: bool,
    pub(super) allow_segmented_upload: bool,
    pub(super) allow_fallback: bool,
    pub(super) remote: RemoteExecutionOptions,
}

/// What to do when remote execution is unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fallback {
    /// Run the command with local ffmpeg.
    Local,
    /// Fail and explain how to allow the fallback. The default.
    Explain,
    /// Fail with the plain error: `--remote` or `--cf-*` require a remote run.
    Never,
}

/// How the client side of a created job ended.
enum JobOutcome {
    Completed,
    /// The API refused to start the job for a reason that allows a fallback.
    /// Confirm cancellation before a local retry, since a proxy can also refuse a start.
    StartRefused(CfmpegError),
}

/// Runs an encode and returns the CLI exit code.
pub(super) async fn run(ffmpeg_args: &[String], options: EncodeOptions) -> Result<i32> {
    if options.force_local {
        eprintln!("  warning: running locally because --local was provided.");
        return fallback::run_local(ffmpeg_args).await;
    }

    let config = Config::load()?;
    let effective_remote = options
        .remote
        .merge_defaults(&config.remote_execution_defaults()?);
    let wait_timeout_seconds = remote_wait_timeout_seconds(&effective_remote);

    let parsed = parser::parse_ffmpeg_args(ffmpeg_args)?;
    if !options.no_download {
        let mut inputs = parsed.inputs.clone();
        inputs.extend(parsed.filter_files.iter().map(|file| Input::LocalFile {
            path: file.path.clone(),
            size: file.size,
        }));
        local_output::preflight(&inputs, &parsed.outputs, parsed.overwrite)?;
    }

    let fallback = fallback_policy(
        options.allow_fallback,
        config.allow_fallback()?,
        &effective_remote,
    );
    let api = match ApiClient::from_config(&config) {
        Ok(api) => api,
        Err(error @ CfmpegError::NotAuthenticated) => {
            return run_locally_or_fail(ffmpeg_args, fallback, &config, &effective_remote, error)
                .await;
        }
        Err(error) => return Err(error),
    };

    let http_client = transfer::streaming_client()?;

    let create_job_request = create_job_request(&parsed, &effective_remote, &options);
    let mut interrupts = Interrupts::listen()?;
    // Not raced against interrupts: giving up on this request could leave a
    // job on the server whose id cfmpeg never learned.
    let job = match api.create_job(&create_job_request).await {
        Ok(job) => job,
        Err(error) if should_fallback_on_create(&error) => {
            // A new local listener would miss a signal received during creation.
            if let Some(interrupt) = interrupts.next().now_or_never() {
                return Err(CfmpegError::Interrupted(interrupt));
            }
            return run_locally_or_fail(ffmpeg_args, fallback, &config, &effective_remote, error)
                .await;
        }
        Err(error) => return Err(error),
    };

    eprintln!("  {} job {}", style("->").cyan(), style(&job.job_id).dim());
    if let Some(size) = describe_job_size(&job.execution) {
        eprintln!("  {} {size}", style("->").cyan());
    }
    eprintln!("  {} starting remote execution", style("->").cyan());

    // Set once the job has completed on the server. From then on a failure is
    // a failed download of a result that was paid for, never a reason to cancel.
    let job_completed = Cell::new(false);
    let work = run_remote_job(
        &api,
        &http_client,
        &job,
        &parsed,
        &options,
        wait_timeout_seconds,
        &job_completed,
    );
    let outcome =
        job::run_remote_work(&api, &job.job_id, &mut interrupts, &job_completed, work).await;

    match outcome {
        Ok(JobOutcome::Completed) => Ok(0),
        Ok(JobOutcome::StartRefused(error)) => {
            // A proxy may return 503 even if the server accepted the start.
            // Never launch a second encode without confirmation of cancellation.
            match job::cancel_remote_job(&api, &job.job_id, &mut interrupts).await {
                Ok(()) => {}
                Err(signal @ CfmpegError::Interrupted(_)) => return Err(signal),
                Err(_) => return Err(error),
            }

            run_locally_or_fail(ffmpeg_args, fallback, &config, &effective_remote, error).await
        }
        Err(error) => {
            if job_completed.get() {
                // A second interrupt gives up on listing the outputs.
                let listing = tokio::select! {
                    listing = api.get_outputs(&job.job_id) => Some(listing),
                    _ = interrupts.next() => None,
                };
                for line in remaining_output_lines(&job.job_id, listing) {
                    eprintln!("  {line}");
                }
            }

            Err(error)
        }
    }
}

fn create_job_request(
    parsed: &ParsedCommand,
    effective_remote: &RemoteExecutionOptions,
    options: &EncodeOptions,
) -> CreateJobRequest {
    let job_inputs: Vec<JobInput> = parsed
        .inputs
        .iter()
        .map(|input| match input {
            Input::LocalFile { path, size } => JobInput {
                filename: transfer::file_name_or(path, "input"),
                size_bytes: *size,
                source: InputSource::Local,
                url: None,
            },
            Input::Special(value) => JobInput {
                filename: value.clone(),
                size_bytes: 0,
                source: InputSource::Special,
                url: None,
            },
            Input::Url(url) => JobInput {
                filename: url.clone(),
                size_bytes: 0,
                source: InputSource::Url,
                url: Some(url.clone()),
            },
        })
        .collect();

    let outputs: Vec<String> = parsed
        .outputs
        .iter()
        .map(|output| output.remote_name.clone())
        .collect();

    let allow_segmented_upload = options.allow_segmented_upload && parsed.filter_files.is_empty();
    CreateJobRequest {
        filter_files: parsed
            .filter_files
            .iter()
            .map(|file| JobFilterFile {
                filename: transfer::file_name_or(&file.path, "subtitle"),
                size_bytes: file.size,
            })
            .collect(),
        ffmpeg_args: parsed.sandbox_args.clone(),
        auto_prepare: true,
        allow_segmented_upload,
        inputs: job_inputs,
        outputs,
        execution: effective_remote.clone(),
        output_delivery: (allow_segmented_upload
            && !options.no_download
            && parsed.outputs.len() == 1)
            .then_some(OutputDeliveryRequest {
                mode: OutputDeliveryMode::ProgressiveBatches,
            }),
    }
}

/// Says how to get the outputs of a completed job when cfmpeg could not
/// deliver them: with `cfmpeg download`, or from the signed URLs directly.
fn remaining_output_lines(job_id: &str, listing: Option<Result<JobOutputResponse>>) -> Vec<String> {
    let mut lines = vec![format!(
        "{} remote job {job_id} completed and was not cancelled; fetch its outputs again with `cfmpeg download {job_id}` while cloud storage still has them",
        style("->").cyan()
    )];

    match listing {
        Some(Ok(listing)) if !listing.outputs.is_empty() => {
            lines.push("or download them from these signed URLs:".to_string());
            lines.extend(
                listing
                    .outputs
                    .iter()
                    .map(|output| format!("{}\t{}", output.filename, output.download_url)),
            );
        }
        Some(Ok(listing)) => {
            lines.push(
                "or download its parts from these signed URLs and join them in this order with ffmpeg's concat demuxer:"
                    .to_string(),
            );
            lines.extend(
                listing
                    .batches
                    .iter()
                    .map(|batch| format!("{}\t{}", batch.filename, batch.download_url)),
            );
        }
        Some(Err(error)) => lines.push(format!("could not list their download URLs: {error}")),
        None => {}
    }

    lines
}

/// Uploads the inputs of a created job, waits for it and delivers its outputs.
async fn run_remote_job(
    api: &ApiClient,
    http_client: &Client,
    job: &CreateJobResponse,
    parsed: &ParsedCommand,
    options: &EncodeOptions,
    wait_timeout_seconds: u64,
    job_completed: &Cell<bool>,
) -> Result<JobOutcome> {
    if !parsed.filter_files.is_empty()
        && (job.ingest.mode != IngestMode::Durable
            || job.output_delivery.mode == OutputDeliveryMode::ProgressiveBatches)
    {
        return Err(CfmpegError::Protocol(
            "subtitle jobs require durable uploads and final output delivery".into(),
        ));
    }
    if job.ingest.mode == IngestMode::SegmentedUpload && !options.allow_segmented_upload {
        return Err(CfmpegError::Protocol(
            "server requested segmented upload without --cf-segmented-upload".into(),
        ));
    }

    let wait_for_job = |initial: Option<JobStatus>| async move {
        // A repeated start or ingest completion may already report the end of
        // the job. A later failed poll must not undo that confirmation.
        let terminal = initial.and_then(|status| {
            job::terminal_result(&status.status, status.error)
                .map(|result| result.map(|()| status.output))
        });
        let finished = match terminal {
            Some(result) => result,
            None => {
                job::wait_for_completion(api, http_client, &job.job_id, wait_timeout_seconds).await
            }
        };
        if finished.is_ok() {
            job_completed.set(true);
        }
        finished
    };
    let local_inputs: Vec<_> = parsed
        .inputs
        .iter()
        .filter_map(|input| match input {
            Input::LocalFile { path, .. } => Some(path.as_path()),
            Input::Special(_) | Input::Url(_) => None,
        })
        .chain(parsed.filter_files.iter().map(|file| file.path.as_path()))
        .collect();

    let prepare = async {
        if !job.prepared {
            api.prepare_job(&job.job_id).await?;
        }
        Ok::<(), CfmpegError>(())
    };

    if job.output_delivery.mode == OutputDeliveryMode::ProgressiveBatches
        && (options.no_download || parsed.outputs.len() != 1)
    {
        return Err(CfmpegError::Protocol(
            "unexpected progressive delivery plan".into(),
        ));
    }

    let listing = match job.ingest.mode {
        IngestMode::Unknown => {
            return Err(CfmpegError::Protocol("unsupported job ingest mode".into()))
        }
        IngestMode::DirectStream => {
            let [input_path] = local_inputs.as_slice() else {
                return Err(CfmpegError::Protocol(
                    "direct stream jobs require exactly one local input".to_string(),
                ));
            };

            eprintln!(
                "  {} direct streaming enabled for this job",
                style("->").cyan()
            );
            eprintln!();

            // The worker can post completion before its HTTP response arrives.
            // Keep the stream bounded even when the monitor has already returned.
            let upload = async {
                tokio::time::timeout(
                    std::time::Duration::from_secs(wait_timeout_seconds),
                    stream::stream_input(http_client, &job.ingest, input_path),
                )
                .await
                .map_err(|_| CfmpegError::JobTimeout(wait_timeout_seconds))?
            };
            let (listing, ()) = tokio::try_join!(wait_for_job(None), upload)?;
            listing
        }
        IngestMode::SegmentedUpload => {
            let [input_path] = local_inputs.as_slice() else {
                return Err(CfmpegError::Protocol(
                    "segmented upload jobs require exactly one local input".to_string(),
                ));
            };

            eprintln!(
                "  {} segmented ingest enabled for this job",
                style("->").cyan()
            );
            let use_progressive_batches =
                job.output_delivery.mode == OutputDeliveryMode::ProgressiveBatches;

            if use_progressive_batches {
                eprintln!(
                    "  {} progressive batch downloads enabled for this job",
                    style("->").cyan()
                );
            }
            eprintln!();

            let ingest_then_wait = async {
                let (_, segment_count) = tokio::try_join!(
                    prepare,
                    segmented_upload::upload_segmented_file(
                        api,
                        http_client,
                        input_path,
                        &job.job_id,
                        &job.ingest,
                    ),
                )?;
                eprintln!();
                let status = api
                    .complete_segmented_ingest(
                        &job.job_id,
                        &CompleteIngestRequest { segment_count },
                    )
                    .await?;

                wait_for_job(Some(status)).await
            };

            if use_progressive_batches {
                let (finished, completion) = tokio::sync::oneshot::channel();
                let monitor = async {
                    let listing = ingest_then_wait.await?;
                    // The downloader may already have returned a transfer error.
                    let _ = finished.send(listing);
                    Ok(())
                };
                let download = download::download_progressive_batches(
                    api,
                    http_client,
                    &job.job_id,
                    &parsed.outputs[0].path,
                    completion,
                    parsed.overwrite,
                );
                job::wait_with_progressive_download(monitor, download).await?;

                eprintln!();
                local_output::print_completion(&parsed.outputs);
                return Ok(JobOutcome::Completed);
            }

            ingest_then_wait.await?
        }
        IngestMode::Durable => {
            if job.uploads.len() != local_inputs.len() {
                return Err(CfmpegError::Protocol(
                    "upload target count does not match local inputs".into(),
                ));
            }
            for (path, target) in local_inputs.iter().zip(&job.uploads) {
                if target.method == UploadMethod::Unknown
                    || target.filename.trim() != transfer::file_name_or(path, "input").trim()
                {
                    return Err(CfmpegError::Protocol(format!(
                        "unexpected upload target for {}",
                        path.display()
                    )));
                }
            }

            let mut multipart_uploads = Vec::new();
            if !local_inputs.is_empty() {
                eprintln!();
                let warmup = async {
                    if let Err(error) = prepare.await {
                        eprintln!("  warning: remote worker warmup failed; continuing with the normal start path.");
                        eprintln!("  note: {error}");
                        eprintln!();
                    }
                    Ok::<(), CfmpegError>(())
                };
                let upload_all = futures::stream::iter(local_inputs.into_iter().zip(&job.uploads))
                    .map(|(path, target)| async move {
                        let parts = upload::upload_file(http_client, path, target).await?;
                        Ok::<_, CfmpegError>((!parts.is_empty()).then_some(
                            CompletedMultipartUpload {
                                file_id: target.file_id,
                                parts,
                            },
                        ))
                    })
                    .buffer_unordered(4)
                    .try_filter_map(futures::future::ok)
                    .try_collect();
                ((), multipart_uploads) = tokio::try_join!(warmup, upload_all)?;
                eprintln!();
            }

            let status = match api
                .start_job(&job.job_id, &StartJobRequest { multipart_uploads })
                .await
            {
                Ok(status) => status,
                Err(error) if should_fallback_to_local(&error) => {
                    return Ok(JobOutcome::StartRefused(error));
                }
                Err(error) => return Err(error),
            };

            wait_for_job(Some(status)).await?
        }
    };

    let outputs = match listing {
        Some(listing) => listing,
        None => api.get_outputs(&job.job_id).await?,
    };

    if options.no_download {
        if outputs.outputs.is_empty() {
            return Err(CfmpegError::Protocol(
                "job completed without any downloadable outputs".into(),
            ));
        }
        eprintln!();
        eprintln!(
            "  {} remote outputs are ready. Skipping local download.",
            style("ok").green().bold()
        );
        download::print_output_urls(&outputs.outputs)?;
        eprintln!();
        eprintln!("  {} complete.", style("ok").green().bold());
    } else {
        eprintln!();
        eprintln!("  {} downloading outputs", style("->").cyan());
        if outputs.delivery_mode == OutputDeliveryMode::ProgressiveBatches {
            let [target] = parsed.outputs.as_slice() else {
                return Err(CfmpegError::Protocol(
                    "progressive delivery requires exactly one output".into(),
                ));
            };
            download::download_completed_batches(
                http_client,
                outputs,
                &target.path,
                parsed.overwrite,
            )
            .await?;
        } else {
            download::download_outputs(
                http_client,
                &outputs.outputs,
                &parsed.outputs,
                parsed.overwrite,
            )
            .await?;
        }
        eprintln!();
        local_output::print_completion(&parsed.outputs);
    }

    Ok(JobOutcome::Completed)
}

/// Ends a run that cannot execute remotely because of `error`: with local
/// ffmpeg when the fallback is allowed, with an error otherwise.
async fn run_locally_or_fail(
    ffmpeg_args: &[String],
    fallback: Fallback,
    config: &Config,
    effective_remote: &RemoteExecutionOptions,
    error: CfmpegError,
) -> Result<i32> {
    let reason = if api_error_code(&error) == Some("insufficient_funds") {
        format!(
            "remote balance is too low; top up at {}",
            config.dashboard_billing_url()
        )
    } else {
        error.to_string()
    };

    match fallback {
        Fallback::Never => Err(error),
        Fallback::Explain => Err(CfmpegError::RemoteUnavailable { reason }),
        Fallback::Local => {
            eprintln!(
                "  {} remote execution is unavailable ({reason}); running locally with ffmpeg because fallback is allowed.",
                style("warning:").yellow().bold()
            );
            if !effective_remote.is_empty() {
                eprintln!(
                    "  note: ignoring requested remote execution settings during local fallback."
                );
            }
            eprintln!();

            fallback::run_local(ffmpeg_args).await
        }
    }
}

fn fallback_policy(
    allowed_by_flag: bool,
    allowed_by_config: bool,
    effective_remote: &RemoteExecutionOptions,
) -> Fallback {
    if allowed_by_flag || (allowed_by_config && !effective_remote.strict_remote) {
        Fallback::Local
    } else if effective_remote.strict_remote {
        Fallback::Never
    } else {
        Fallback::Explain
    }
}

/// One line naming the machine a job runs on and its price, or `None` when the
/// server did not say.
fn describe_job_size(execution: &JobExecution) -> Option<String> {
    let cores = execution.cpu()?;
    let memory_mb = execution.memory_mb()?;
    let memory = if memory_mb % 1024 == 0 {
        format!("{} GiB", memory_mb / 1024)
    } else {
        format!("{:.1} GiB", memory_mb as f64 / 1024.0)
    };
    let cores_label = if cores == 1 { "core" } else { "cores" };
    let chosen = if execution.sized_automatically {
        ", sized for this job"
    } else {
        ""
    };
    let price = execution
        .per_minute_millicents
        .map(|millicents| format!(", ${:.3}/min", millicents as f64 / 100_000.0))
        .unwrap_or_default();

    Some(format!(
        "{cores} {cores_label} \u{b7} {memory}{chosen}{price}"
    ))
}

fn remote_wait_timeout_seconds(effective_remote: &RemoteExecutionOptions) -> u64 {
    effective_remote
        .timeout_seconds
        .map(u64::from)
        .unwrap_or(job::DEFAULT_JOB_TIMEOUT_SECS)
}

fn should_fallback_on_create(error: &CfmpegError) -> bool {
    matches!(
        error,
        CfmpegError::ApiUnreachable(_)
            | CfmpegError::Http(_)
            | CfmpegError::Api {
                status: 500..=599,
                ..
            }
    ) || should_fallback_to_local(error)
}

fn should_fallback_to_local(error: &CfmpegError) -> bool {
    matches!(
        error,
        CfmpegError::Api { status, code, .. }
            if matches!(status, 402 | 404 | 405 | 501 | 503)
                || code.as_deref() == Some("insufficient_funds")
    )
}

fn api_error_code(error: &CfmpegError) -> Option<&str> {
    match error {
        CfmpegError::Api { code, .. } => code.as_deref(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        describe_job_size, fallback_policy, remote_wait_timeout_seconds, should_fallback_to_local,
        Fallback,
    };
    use crate::api::JobExecution;
    use crate::error::CfmpegError;
    use crate::remote::RemoteExecutionOptions;

    #[test]
    fn prewarms_jobs_with_and_without_uploads() {
        use crate::parser::{Input, Overwrite, ParsedCommand};

        for input in [
            Input::Url("https://example.test/input.mov".into()),
            Input::Special("testsrc".into()),
            Input::LocalFile {
                path: "input.mov".into(),
                size: 100,
            },
        ] {
            let parsed = ParsedCommand {
                inputs: vec![input],
                filter_files: vec![],
                outputs: vec![],
                sandbox_args: vec![],
                overwrite: Overwrite::Allowed,
            };
            let request = super::create_job_request(
                &parsed,
                &RemoteExecutionOptions::default(),
                &super::EncodeOptions::default(),
            );
            assert_eq!(serde_json::to_value(request).unwrap()["auto_prepare"], true);
        }
    }

    #[test]
    fn subtitle_request_declares_files_separately_and_disables_segmentation() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("cap.srt");
        std::fs::write(&file, "captions").unwrap();
        let args = [
            "-i".into(),
            "https://example.test/input.mov".into(),
            "-vf".into(),
            format!("subtitles={}", file.display()),
            "out.mp4".into(),
        ];
        let parsed = crate::parser::parse_ffmpeg_args(&args).unwrap();
        let options = super::EncodeOptions {
            allow_segmented_upload: true,
            ..Default::default()
        };
        let request = serde_json::to_value(super::create_job_request(
            &parsed,
            &options.remote,
            &options,
        ))
        .unwrap();
        assert_eq!(
            request["filter_files"],
            serde_json::json!([{"filename":"cap.srt","size_bytes":8}])
        );
        assert_eq!(
            request["ffmpeg_args"][3],
            "subtitles=/tmp/cfmpeg/inputs/filter_0.srt"
        );
        assert!(request.get("allow_segmented_upload").is_none());
        assert!(request.get("output_delivery").is_none());
    }

    #[test]
    fn segmented_upload_and_progressive_delivery_require_opt_in() {
        let mut parsed = crate::parser::parse_ffmpeg_args(&[
            "-i".into(),
            "https://example.test/input.mov".into(),
            "out.mp4".into(),
        ])
        .unwrap();
        let mut options = super::EncodeOptions::default();
        let payload = |parsed: &crate::parser::ParsedCommand, options: &super::EncodeOptions| {
            serde_json::to_value(super::create_job_request(parsed, &options.remote, options))
                .unwrap()
        };
        let default = payload(&parsed, &options);
        assert!(default.get("allow_segmented_upload").is_none());
        assert!(default.get("output_delivery").is_none());

        options.allow_segmented_upload = true;
        let opted_in = payload(&parsed, &options);
        assert_eq!(opted_in["allow_segmented_upload"], true);
        assert_eq!(opted_in["output_delivery"]["mode"], "progressive_batches");
        assert!(opted_in.get("execution").is_none());

        options.remote.cpu = Some(8);
        options.no_download = true;
        let cloud_only = payload(&parsed, &options);
        assert_eq!(cloud_only["allow_segmented_upload"], true);
        assert_eq!(cloud_only["execution"], serde_json::json!({"cpu": 8}));
        assert!(cloud_only.get("output_delivery").is_none());

        options.no_download = false;
        parsed.outputs.push(crate::parser::Output {
            path: "second.mp4".into(),
            remote_name: "output_1.mp4".into(),
        });
        let multiple = payload(&parsed, &options);
        assert_eq!(multiple["allow_segmented_upload"], true);
        assert!(multiple.get("output_delivery").is_none());
    }

    #[test]
    fn falls_back_for_insufficient_funds_errors() {
        assert!(should_fallback_to_local(&CfmpegError::Api {
            status: 402,
            code: Some("insufficient_funds".to_string()),
            message: "Insufficient prepaid balance.".to_string(),
        }));
    }

    fn job_execution(json: &str) -> JobExecution {
        serde_json::from_str(json).expect("execution should deserialize")
    }

    #[test]
    fn describes_a_size_the_server_chose() {
        let execution = job_execution(
            r#"{"resolved": {"cpu": 32, "memory_mb": 131072}, "sized_automatically": true, "per_minute_millicents": 16880}"#,
        );

        assert_eq!(
            describe_job_size(&execution).as_deref(),
            Some("32 cores \u{b7} 128 GiB, sized for this job, $0.169/min")
        );
    }

    #[test]
    fn describes_a_size_the_caller_chose() {
        let execution = job_execution(
            r#"{"resolved": {"cpu": 1, "memory_mb": 1536}, "sized_automatically": false, "per_minute_millicents": 394}"#,
        );

        assert_eq!(
            describe_job_size(&execution).as_deref(),
            Some("1 core \u{b7} 1.5 GiB, $0.004/min")
        );
    }

    #[test]
    fn says_nothing_about_size_when_the_server_did_not_report_one() {
        assert_eq!(describe_job_size(&JobExecution::default()), None);
        assert_eq!(
            describe_job_size(&job_execution(r#"{"resolved": []}"#)),
            None
        );
    }

    #[test]
    fn fallback_is_explained_but_not_taken_by_default() {
        let remote = RemoteExecutionOptions {
            profile: Some("balanced".to_string()),
            ..RemoteExecutionOptions::default()
        };

        assert_eq!(fallback_policy(false, false, &remote), Fallback::Explain);
    }

    #[test]
    fn fallback_is_taken_when_the_flag_or_the_config_allows_it() {
        let remote = RemoteExecutionOptions::default();

        assert_eq!(fallback_policy(true, false, &remote), Fallback::Local);
        assert_eq!(fallback_policy(false, true, &remote), Fallback::Local);
    }

    #[test]
    fn strict_remote_requests_never_fall_back_on_config_alone() {
        let remote = RemoteExecutionOptions {
            cpu: Some(8),
            strict_remote: true,
            ..RemoteExecutionOptions::default()
        };

        assert_eq!(fallback_policy(false, true, &remote), Fallback::Never);
        assert_eq!(fallback_policy(false, false, &remote), Fallback::Never);
    }

    #[test]
    fn remote_wait_timeout_prefers_configured_timeout() {
        let remote = RemoteExecutionOptions {
            timeout_seconds: Some(45),
            ..RemoteExecutionOptions::default()
        };

        assert_eq!(remote_wait_timeout_seconds(&remote), 45);
    }
}
