//! Batch command: run build+test+push on multiple repos.

use crate::{exit_codes, is_tty, resolve_repo_path, CommandResult, FleetState};
use anyhow::Result;
use colored::Colorize;
use std::process::Command;

pub fn run(
    repo_paths: &[String],
    max_jobs: usize,
    _state: &mut FleetState,
) -> Result<CommandResult> {
    if repo_paths.is_empty() {
        return Ok(CommandResult::fail(
            "batch",
            None,
            "No repo paths provided".to_string(),
            exit_codes::BUILD_ERROR,
        ));
    }

    if max_jobs == 0 {
        return Ok(CommandResult::fail(
            "batch",
            None,
            "--jobs must be at least 1",
            exit_codes::BUILD_ERROR,
        ));
    }
    if let Some(why) = repo_paths
        .iter()
        .find_map(|p| crate::check_repo_path(p).err())
    {
        return Ok(CommandResult::fail(
            "batch",
            None,
            why,
            exit_codes::BUILD_ERROR,
        ));
    }

    if is_tty() {
        println!(
            "{} Batching {} repos (max {} parallel)",
            "⚡".blue().bold(),
            repo_paths.len().to_string().cyan(),
            max_jobs.to_string().cyan()
        );
    }

    let mut results: Vec<CommandResult> = Vec::new();

    for chunk in repo_paths.chunks(max_jobs) {
        let mut handles = Vec::new();

        for repo_path in chunk {
            let repo = repo_path.clone();
            let handle = std::thread::spawn(move || process_repo(&repo));
            handles.push(handle);
        }

        for handle in handles {
            match handle.join() {
                Ok((build_result, push_result)) => {
                    results.push(build_result);
                    if let Some(pr) = push_result {
                        results.push(pr);
                    }
                }
                Err(_) => {
                    results.push(CommandResult::fail(
                        "batch",
                        None,
                        "Thread panicked".to_string(),
                        exit_codes::BUILD_ERROR,
                    ));
                }
            }
        }
    }

    let total = results.len();
    let succeeded = results.iter().filter(|r| r.success).count();
    let failed = total - succeeded;

    // Print summary
    if is_tty() {
        println!("\n{} Batch Summary:", "📊".blue().bold());
        for r in &results {
            let status = if r.success {
                "✓".green()
            } else {
                "✗".red()
            };
            println!("  {} [{}] {}", status, r.command, r.message);
        }
        println!(
            "\n  Total: {} | Passed: {} | Failed: {}",
            total.to_string().cyan(),
            succeeded.to_string().green(),
            failed.to_string().red()
        );
    }

    Ok(aggregate_results(&results))
}

/// Roll up per-repo results into a single batch `CommandResult`.
///
/// The batch is considered successful only if every sub-result succeeded.
/// On failure the exit code is the most severe among the failing sub-results
/// (preserving the documented 0/1/2/3 exit-code contract from the README) —
/// previously this value was computed into `_exit_code` and thrown away, so
/// `fleet-build batch` always exited 0 even when every build failed.
pub fn aggregate_results(results: &[CommandResult]) -> CommandResult {
    let total = results.len();
    let succeeded = results.iter().filter(|r| r.success).count();
    let failed = total.saturating_sub(succeeded);

    let exit_code = results
        .iter()
        .filter(|r| !r.success)
        .map(|r| r.exit_code)
        .max()
        .unwrap_or(exit_codes::SUCCESS);

    let message = if failed == 0 {
        format!("Batch complete: {}/{} passed", succeeded, total)
    } else {
        format!(
            "Batch complete: {}/{} passed, {} failed",
            succeeded, total, failed
        )
    };

    let result = if failed == 0 {
        CommandResult::ok("batch", None, message)
    } else {
        CommandResult::fail("batch", None, message, exit_code)
    };

    result.with_details(serde_json::json!({
        "total": total,
        "succeeded": succeeded,
        "failed": failed,
        "results": results.iter().map(|r| serde_json::json!({
            "command": r.command,
            "repo": r.repo,
            "success": r.success,
            "message": r.message,
        })).collect::<Vec<_>>(),
    }))
}

fn process_repo(repo_path: &str) -> (CommandResult, Option<CommandResult>) {
    let resolved = resolve_repo_path(repo_path);
    let repo_str = resolved.to_string_lossy().to_string();

    // Build + Test
    let output = Command::new("cargo")
        .args(["test", "--all"])
        .current_dir(&resolved)
        .env("TERM", "dumb")
        .output();

    let build_result = match output {
        Ok(o) => {
            let success = o.status.success();
            let stdout = String::from_utf8_lossy(&o.stdout).to_string();
            let stderr = String::from_utf8_lossy(&o.stderr).to_string();
            let exit_code = if success {
                exit_codes::SUCCESS
            } else {
                exit_codes::TEST_FAILURE
            };
            CommandResult {
                command: "build".into(),
                repo: Some(repo_str.clone()),
                success,
                exit_code,
                message: if success {
                    "Build passed".into()
                } else {
                    format!("Build failed: {}{}", stdout, stderr)
                },
                details: None,
            }
        }
        Err(e) => CommandResult::fail(
            "build",
            Some(repo_str.clone()),
            e.to_string(),
            exit_codes::BUILD_ERROR,
        ),
    };

    // If build passed, try push
    let push_result = if build_result.success {
        let push_output = Command::new("git")
            .args(["push"])
            .current_dir(&resolved)
            .output();

        match push_output {
            Ok(o) if o.status.success() => Some(CommandResult::ok(
                "push",
                Some(repo_str),
                "Pushed".to_string(),
            )),
            Ok(o) => {
                let stderr = String::from_utf8_lossy(&o.stderr).to_string();
                Some(CommandResult::fail(
                    "push",
                    Some(repo_str),
                    format!("Push failed: {}", stderr),
                    exit_codes::PUSH_ERROR,
                ))
            }
            Err(e) => Some(CommandResult::fail(
                "push",
                Some(repo_str),
                e.to_string(),
                exit_codes::PUSH_ERROR,
            )),
        }
    } else {
        None
    };

    (build_result, push_result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CommandResult;

    fn ok_build(repo: &str) -> CommandResult {
        CommandResult::ok("build", Some(repo.into()), "Build passed")
    }

    fn fail_build(repo: &str, code: i32) -> CommandResult {
        CommandResult::fail("build", Some(repo.into()), "Build failed", code)
    }

    fn fail_push(repo: &str, code: i32) -> CommandResult {
        CommandResult::fail("push", Some(repo.into()), "Push failed", code)
    }

    #[test]
    fn test_aggregate_empty_is_success() {
        let r = aggregate_results(&[]);
        assert!(r.success);
        assert_eq!(r.exit_code, exit_codes::SUCCESS);
    }

    #[test]
    fn test_aggregate_all_success() {
        let r = aggregate_results(&[ok_build("/a"), ok_build("/b")]);
        assert!(r.success);
        assert_eq!(r.exit_code, exit_codes::SUCCESS);
        let d = r.details.unwrap();
        assert_eq!(d["succeeded"], 2);
        assert_eq!(d["failed"], 0);
    }

    #[test]
    fn test_aggregate_propagates_failure_exit_code() {
        // Regression: previously batch always returned success=ok regardless
        // of sub-results, so `fleet-build batch` exited 0 even when every
        // build failed.
        let r = aggregate_results(&[
            fail_build("/a", exit_codes::TEST_FAILURE),
            fail_build("/b", exit_codes::TEST_FAILURE),
        ]);
        assert!(!r.success);
        assert_eq!(r.exit_code, exit_codes::TEST_FAILURE);
        assert_eq!(r.details.as_ref().unwrap()["failed"], 2);
    }

    #[test]
    fn test_aggregate_takes_most_severe_exit_code() {
        // Mix of test failure (1), build error (2), and push error (3):
        // the rollup should report the most severe (3).
        let r = aggregate_results(&[
            ok_build("/a"),
            fail_build("/b", exit_codes::TEST_FAILURE),
            fail_build("/c", exit_codes::BUILD_ERROR),
            fail_push("/d", exit_codes::PUSH_ERROR),
        ]);
        assert!(!r.success);
        assert_eq!(r.exit_code, exit_codes::PUSH_ERROR);
    }

    #[test]
    fn test_aggregate_message_includes_failed_count() {
        let r = aggregate_results(&[ok_build("/a"), fail_build("/b", exit_codes::TEST_FAILURE)]);
        assert!(r.message.contains("1 failed"));
        assert!(r.message.contains("1/2 passed"));
    }
}
