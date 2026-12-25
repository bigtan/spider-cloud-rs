#![forbid(unsafe_code)]

mod config;
mod notification;

use anyhow::{Context, Result};
use spider_common::archive::{ArchiveConfig, create_archive};
use spider_common::cli::{CliAction, parse_cli_os};
use spider_common::fs::{create_private_dir_all, validate_safe_name};
use spider_common::logging;
use spider_common::template::TemplateContext;
use spider_uploader::{FileDigests, UploadCoordinator, compute_file_digests_for};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use tracing::{error, info, warn};

use crate::config::{BackupItem, Config};
use crate::notification::{BackupItemOutcome, NotificationManager};

const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(3600);
const SECRET_ENV_VARS: &[&str] = &[
    "BAIDU_APP_KEY",
    "BAIDU_APP_SECRET",
    "CLOUD189_USERNAME",
    "CLOUD189_PASSWORD",
    "CLOUD189_USE_QR",
    "CHANIFY_URL",
    "CHANIFY_TOKEN",
    "EMAIL_SENDER",
    "EMAIL_PASSWORD",
    "EMAIL_RECIPIENT",
    "EMAIL_SMTP_HOST",
    "EMAIL_SMTP_PORT",
    "PUSHGO_URL",
    "PUSHGO_API_TOKEN",
    "PUSHGO_HEX_KEY",
    "PUSHGO_CHANNEL_ID",
    "PUSHGO_PASSWORD",
    "BAIDU_OCR_API_KEY",
    "BAIDU_OCR_SECRET_KEY",
    "CFMMC_ACCOUNTS",
    "CFMMC_PASSWORDS",
];

fn main() -> Result<()> {
    let args = match parse_cli_os(
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION"),
        "Create compressed backup archives and upload them to cloud storage",
        std::env::args_os().skip(1),
    )? {
        CliAction::PrintHelp(text) | CliAction::PrintVersion(text) => {
            println!("{text}");
            return Ok(());
        }
        CliAction::Run(args) => args,
    };

    let mut config = Config::from_toml(&args.config_path, args.date_override.as_deref())
        .context("Failed to load configuration")?;
    logging::init_default(config.debug)?;

    info!("Backup to Cloud started - Processing date: {}", config.date);
    info!("Running on server: {}", config.server_location);

    config.validate()?;

    let notification_manager = NotificationManager::from_config(&config)?;
    let mut coordinator = UploadCoordinator::from_config(&config.uploader, args.dry_run)?;

    if args.dry_run {
        info!(
            "Dry run mode enabled; validated {} backup item(s) using work_dir '{}'",
            config.backups.len(),
            config.work_dir.display()
        );
        for item in &config.backups {
            let safe_name = validate_safe_name(&item.archive_name, "archive_name")?;
            let mut ctx = TemplateContext::with_date(config.date.as_str());
            ctx.insert("server_location", config.server_location.as_str());
            ctx.insert("archive_name", safe_name.as_str());
            let source_path = resolve_source_path(item, &ctx)?;
            let remote_dir = ctx.expand(&item.remote_dir);
            info!(
                "[dry-run] Would archive '{}' from '{}' -> '{}' (remote: '{}')",
                safe_name,
                source_path.display(),
                config
                    .work_dir
                    .join(format!("{safe_name}-{}.tar.zst", config.date))
                    .display(),
                remote_dir
            );
        }
        return Ok(());
    }

    create_private_dir_all(&config.work_dir).with_context(|| {
        format!(
            "Failed to create work directory: {}",
            config.work_dir.display()
        )
    })?;

    let archive_cfg = ArchiveConfig {
        level: Some(config.compression_level),
        threads: config.threads,
        reuse_existing: false,
    };
    let digest_reqs = coordinator.digest_requirements();
    let command_timeout = resolve_command_timeout();

    let mut failures: Vec<String> = Vec::new();
    let mut outcomes: Vec<BackupItemOutcome> = Vec::with_capacity(config.backups.len());

    // Pipeline CPU/disk-bound command + tar.zst compression + digest hashing (producer)
    // with network-bound multi-cloud upload (consumer) via a bounded 1-slot channel.
    enum StagedBackup<'a> {
        Ready {
            item: &'a BackupItem,
            base_name: String,
            remote_dir: String,
            source_path: PathBuf,
            archive_path: PathBuf,
            digests: FileDigests,
        },
        StageFailed {
            base_name: String,
            remote_dir: String,
            failure_log: String,
            stage_error: String,
        },
    }

    std::thread::scope(|scope| -> Result<()> {
        let (tx, rx) = mpsc::sync_channel::<StagedBackup<'_>>(1);
        let config_ref = &config;
        let archive_cfg_ref = &archive_cfg;

        let producer = scope.spawn(move || {
            for item in &config_ref.backups {
                let base_name = match validate_safe_name(&item.archive_name, "archive_name") {
                    Ok(name) => name,
                    Err(err) => {
                        let _ = tx.send(StagedBackup::StageFailed {
                            base_name: item.archive_name.clone(),
                            remote_dir: item.remote_dir.clone(),
                            failure_log: format!(
                                "[{}] invalid archive_name: {err}",
                                item.archive_name
                            ),
                            stage_error: err.to_string(),
                        });
                        continue;
                    }
                };

                let mut ctx = TemplateContext::with_date(config_ref.date.as_str());
                ctx.insert("server_location", config_ref.server_location.as_str());
                ctx.insert("archive_name", base_name.as_str());

                let remote_dir = ctx.expand(&item.remote_dir);
                let source_path = match resolve_source_path(item, &ctx) {
                    Ok(path) => path,
                    Err(err) => {
                        let message = format!("[{base_name}] invalid source path: {err}");
                        error!("{}", message);
                        let _ = tx.send(StagedBackup::StageFailed {
                            base_name,
                            remote_dir,
                            failure_log: message,
                            stage_error: err.to_string(),
                        });
                        continue;
                    }
                };

                if let Some(command) = item.command.as_deref() {
                    let expanded_command = ctx.expand(command);
                    info!("Running command for backup item: {}", base_name);
                    let workdir = item.command_workdir.as_deref().map(|dir| ctx.expand(dir));
                    let cmd_env = [
                        ("SPIDER_BACKUP_DATE", config_ref.date.as_str()),
                        (
                            "SPIDER_SERVER_LOCATION",
                            config_ref.server_location.as_str(),
                        ),
                        ("SPIDER_ARCHIVE_NAME", base_name.as_str()),
                    ];
                    if let Err(err) = run_command(
                        &expanded_command,
                        workdir.as_deref(),
                        &config_ref.work_dir,
                        &cmd_env,
                        command_timeout,
                    ) {
                        let message = format!("[{base_name}] command failed: {err}");
                        error!("{}", message);
                        let _ = tx.send(StagedBackup::StageFailed {
                            base_name,
                            remote_dir,
                            failure_log: message,
                            stage_error: format!("command failed: {err}"),
                        });
                        continue;
                    }
                }

                if !source_path.exists() {
                    let message = format!(
                        "[{base_name}] source path not found: {}",
                        source_path.display()
                    );
                    error!("{}", message);
                    let _ = tx.send(StagedBackup::StageFailed {
                        base_name,
                        remote_dir,
                        failure_log: message,
                        stage_error: format!("source path not found: {}", source_path.display()),
                    });
                    continue;
                }
                if !source_path.is_dir() && !source_path.is_file() {
                    let message = format!(
                        "[{base_name}] source path is not a file or directory: {}",
                        source_path.display()
                    );
                    error!("{}", message);
                    let _ = tx.send(StagedBackup::StageFailed {
                        base_name,
                        remote_dir,
                        failure_log: message,
                        stage_error: format!(
                            "source path is not a file or directory: {}",
                            source_path.display()
                        ),
                    });
                    continue;
                }

                let archive_path =
                    build_archive_path(&config_ref.work_dir, &base_name, &config_ref.date);
                info!("Creating archive: {}", archive_path.display());
                if let Err(err) = create_archive(&source_path, &archive_path, archive_cfg_ref) {
                    let message = format!("[{base_name}] create archive failed: {err}");
                    error!("{}", message);
                    let _ = tx.send(StagedBackup::StageFailed {
                        base_name,
                        remote_dir,
                        failure_log: message,
                        stage_error: format!("create archive failed: {err}"),
                    });
                    continue;
                }

                match compute_file_digests_for(&archive_path, digest_reqs) {
                    Ok(digests) => {
                        if tx
                            .send(StagedBackup::Ready {
                                item,
                                base_name,
                                remote_dir,
                                source_path,
                                archive_path,
                                digests,
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(err) => {
                        let message = format!("[{base_name}] compute archive digest failed: {err}");
                        error!("{}", message);
                        let _ = tx.send(StagedBackup::StageFailed {
                            base_name,
                            remote_dir,
                            failure_log: message,
                            stage_error: err.to_string(),
                        });
                    }
                }
            }
        });

        for staged in rx {
            match staged {
                StagedBackup::StageFailed {
                    base_name,
                    remote_dir,
                    failure_log,
                    stage_error,
                } => {
                    failures.push(failure_log);
                    outcomes.push(BackupItemOutcome {
                        archive_name: base_name,
                        remote_dir,
                        stage_error: Some(stage_error),
                        attempts: Vec::new(),
                    });
                }
                StagedBackup::Ready {
                    item,
                    base_name,
                    remote_dir,
                    source_path,
                    archive_path,
                    digests,
                } => {
                    let upload_result = match coordinator.upload_with_digests_to_dest(
                        &archive_path,
                        &digests,
                        |_| Some(remote_dir.clone()),
                    ) {
                        Ok(res) => res,
                        Err(err) => {
                            let message = format!("[{base_name}] upload coordinator error: {err}");
                            error!("{}", message);
                            failures.push(message);
                            warn!(
                                "Archive retained because upload errored: {}",
                                archive_path.display()
                            );
                            outcomes.push(BackupItemOutcome {
                                archive_name: base_name,
                                remote_dir,
                                stage_error: Some(err.to_string()),
                                attempts: Vec::new(),
                            });
                            continue;
                        }
                    };

                    let upload_failed = upload_result.attempts.is_empty()
                        || !upload_result.overall_success
                        || upload_result.attempts.iter().any(|a| !a.success);

                    for attempt in &upload_result.attempts {
                        if !attempt.success {
                            let err_text = attempt.error.as_deref().unwrap_or("unknown error");
                            let message = format!(
                                "[{base_name}] upload failed on {}: {err_text}",
                                attempt.name
                            );
                            error!("{}", message);
                            failures.push(message);
                        }
                    }
                    if upload_result.attempts.is_empty() {
                        let message = format!("[{base_name}] no cloud uploaders executed");
                        error!("{}", message);
                        failures.push(message);
                    }

                    outcomes.push(BackupItemOutcome {
                        archive_name: base_name,
                        remote_dir,
                        stage_error: None,
                        attempts: upload_result.attempts,
                    });

                    if upload_failed {
                        warn!(
                            "Archive retained because one or more uploads failed: {}",
                            archive_path.display()
                        );
                        continue;
                    }

                    if !item.keep_archive.unwrap_or(false) {
                        fs::remove_file(&archive_path).with_context(|| {
                            format!(
                                "Failed to remove archive file after upload: {}",
                                archive_path.display()
                            )
                        })?;
                    }
                    if item.command.is_some()
                        && !item.keep_command_source.unwrap_or(true)
                        && source_path.is_file()
                    {
                        fs::remove_file(&source_path).with_context(|| {
                            format!(
                                "Failed to remove command output file: {}",
                                source_path.display()
                            )
                        })?;
                    }
                }
            }
        }

        producer
            .join()
            .map_err(|_| anyhow::anyhow!("backup staging worker panicked"))?;
        Ok(())
    })?;

    notification_manager.send_backup_result(&config.server_location, &config.date, &outcomes);

    if !failures.is_empty() {
        anyhow::bail!(
            "Backup finished with {} failure(s):\n{}",
            failures.len(),
            failures.join("\n")
        );
    }

    info!("Backup uploaded successfully");
    Ok(())
}

fn build_archive_path(work_dir: &Path, archive_name: &str, date: &str) -> PathBuf {
    let base_file_name = format!("{archive_name}-{date}.tar.zst");
    let mut output_path = work_dir.join(base_file_name);
    if output_path.exists() {
        let mut counter = 1usize;
        loop {
            let candidate = work_dir.join(format!("{archive_name}-{date}-{counter}.tar.zst"));
            if !candidate.exists() {
                output_path = candidate;
                break;
            }
            counter += 1;
        }
    }
    output_path
}

fn resolve_source_path(item: &BackupItem, ctx: &TemplateContext) -> Result<PathBuf> {
    let candidate = item
        .source_path
        .as_deref()
        .or(item.source_dir.as_deref())
        .context("Missing source_path/source_dir in backup item")?;
    let expanded = ctx.expand(candidate);
    let trimmed = expanded.trim();
    if trimmed.is_empty() {
        anyhow::bail!("source_path/source_dir cannot be empty");
    }
    Ok(PathBuf::from(trimmed))
}

fn resolve_command_timeout() -> Duration {
    std::env::var("SPIDER_COMMAND_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&secs| secs > 0)
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_COMMAND_TIMEOUT)
}

fn run_command(
    command: &str,
    workdir: Option<&str>,
    work_dir_env: &Path,
    extra_env: &[(&str, &str)],
    timeout: Duration,
) -> Result<()> {
    let mut cmd = {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let mut command_builder = Command::new("cmd");
            // `cmd.exe` does not understand MSVCRT `\"` escaping produced by `.arg(command)`;
            // `/S /C "<command>"` via `raw_arg` preserves quoted Windows paths verbatim.
            command_builder
                .arg("/S")
                .arg("/C")
                .raw_arg(format!("\"{command}\""));
            command_builder
        }
        #[cfg(not(windows))]
        {
            let mut command_builder = Command::new("sh");
            command_builder.args(["-c", command]);
            command_builder
        }
    };

    cmd.stdin(Stdio::null());
    for &secret_var in SECRET_ENV_VARS {
        cmd.env_remove(secret_var);
    }
    cmd.env("SPIDER_WORK_DIR", work_dir_env);
    for &(k, v) in extra_env {
        cmd.env(k, v);
    }

    if let Some(dir) = workdir {
        let dir_path = Path::new(dir);
        if !dir_path.is_dir() {
            anyhow::bail!("Command workdir is not a directory: {}", dir);
        }
        cmd.current_dir(dir_path);
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("Failed to spawn command: {}", command))?;
    let deadline = Instant::now() + timeout;

    loop {
        if let Some(status) = child
            .try_wait()
            .with_context(|| format!("Failed waiting on command: {}", command))?
        {
            if !status.success() {
                anyhow::bail!("Command failed with exit code: {}", status);
            }
            return Ok(());
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("Command timed out after {}s", timeout.as_secs_f32());
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_archive_path_uses_work_dir_and_avoids_collisions() {
        let dir = std::env::temp_dir().join(format!(
            "backup_to_cloud_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();

        let p1 = build_archive_path(&dir, "demo", "20260211");
        assert_eq!(p1, dir.join("demo-20260211.tar.zst"));
        fs::write(&p1, b"existing").unwrap();

        let p2 = build_archive_path(&dir, "demo", "20260211");
        assert_eq!(p2, dir.join("demo-20260211-1.tar.zst"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn template_context_expands_item_placeholders() {
        let mut ctx = TemplateContext::with_date("20260211");
        ctx.insert("archive_name", "demo");
        assert_eq!(ctx.expand("/a/{archive_name}/{date}"), "/a/demo/20260211");
    }

    #[test]
    fn run_command_strips_secret_env_and_enforces_timeout() {
        let dir = std::env::temp_dir().join(format!(
            "backup_cmd_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let out_file = dir.join("env_check.txt");

        let check_cmd = if cfg!(windows) {
            format!(
                "echo %BAIDU_APP_SECRET%:%SPIDER_ARCHIVE_NAME% > \"{}\"",
                out_file.display()
            )
        } else {
            format!(
                "printf '%s:%s' \"$BAIDU_APP_SECRET\" \"$SPIDER_ARCHIVE_NAME\" > '{}'",
                out_file.display()
            )
        };

        run_command(
            &check_cmd,
            None,
            &dir,
            &[("SPIDER_ARCHIVE_NAME", "db_backup")],
            Duration::from_secs(10),
        )
        .unwrap();
        let content = fs::read_to_string(&out_file).unwrap();
        if cfg!(windows) {
            // In cmd.exe, unset %VAR% remains unexpanded literal "%VAR%".
            assert!(content.trim().contains("%BAIDU_APP_SECRET%:db_backup"));
        } else {
            assert_eq!(content.trim(), ":db_backup");
        }

        // Verify timeout kills hung child cleanly
        let sleep_cmd = if cfg!(windows) {
            "ping -n 5 127.0.0.1 > NUL"
        } else {
            "sleep 5"
        };
        let err = run_command(sleep_cmd, None, &dir, &[], Duration::from_millis(120)).unwrap_err();
        assert!(err.to_string().contains("timed out"));

        let _ = fs::remove_dir_all(&dir);
    }
}
