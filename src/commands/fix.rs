//! Fix command: parse errors and apply common automated fixes.

use crate::{exit_codes, is_tty, resolve_repo_path, CommandResult, FleetState, RepoState};
use anyhow::Result;
use colored::Colorize;
use std::path::Path;

/// A fix that can be automatically applied.
#[derive(Debug, Clone)]
pub struct AutoFix {
    pub description: String,
    pub file: String,
    pub action: FixAction,
}

#[derive(Debug, Clone)]
pub enum FixAction {
    /// Add a derive macro: #[derive(...)]
    AddDerive { derive: String, struct_name: String },
    /// Add an import: use ...;
    AddImport { path: String, file: String },
    /// Fix a type mismatch
    FixType {
        file: String,
        old: String,
        new: String,
    },
}

pub fn run(repo_path: &str, errors: Option<&str>, state: &mut FleetState) -> Result<CommandResult> {
    if let Err(why) = crate::check_repo_path(repo_path) {
        return Ok(CommandResult::fail(
            "fix",
            Some(repo_path.to_string()),
            why,
            exit_codes::BUILD_ERROR,
        ));
    }
    let resolved = resolve_repo_path(repo_path);
    let repo_str = resolved.to_string_lossy().to_string();

    if !resolved.exists() {
        return Ok(CommandResult::fail(
            "fix",
            Some(repo_str),
            format!("Path does not exist: {}", resolved.display()),
            exit_codes::BUILD_ERROR,
        ));
    }

    if is_tty() {
        println!(
            "{} Analyzing errors in {}",
            "🔧".to_string().blue().bold(),
            repo_str.cyan()
        );
    }

    // Get error text: from argument, or from last build state
    let error_text = match errors {
        Some(e) => e.to_string(),
        None => {
            // Try to get from last cargo test output
            let output = std::process::Command::new("cargo")
                .args(["test", "--all", "--no-run"])
                .current_dir(&resolved)
                .env("TERM", "dumb")
                .output();
            match output {
                Ok(o) => {
                    let stdout = String::from_utf8_lossy(&o.stdout).to_string();
                    let stderr = String::from_utf8_lossy(&o.stderr).to_string();
                    format!("{}\n{}", stdout, stderr)
                }
                Err(_) => {
                    return Ok(CommandResult::fail(
                        "fix",
                        Some(repo_str.clone()),
                        "No error output available. Run 'fleet-build build' first or pass --errors"
                            .to_string(),
                        exit_codes::BUILD_ERROR,
                    ));
                }
            }
        }
    };

    // Parse errors and generate fixes
    let fixes = parse_errors(&error_text);

    if fixes.is_empty() {
        if is_tty() {
            println!(
                "  {} No auto-fixable errors found",
                "ℹ️".to_string().yellow()
            );
        }
        return Ok(CommandResult::ok(
            "fix",
            Some(repo_str),
            "No auto-fixable errors found",
        ));
    }

    // Apply fixes
    let mut applied = 0;
    let mut failed = 0;
    for fix in &fixes {
        match apply_fix(&resolved, fix) {
            Ok(true) => {
                applied += 1;
                if is_tty() {
                    println!("  {} Applied: {}", "✓".green(), fix.description);
                }
            }
            Ok(false) => {
                // Fix not applicable
            }
            Err(e) => {
                failed += 1;
                if is_tty() {
                    println!("  {} Failed: {} — {}", "✗".red(), fix.description, e);
                }
            }
        }
    }

    // Update state
    let existing = state.get_repo(&repo_str);
    let repo_state = RepoState {
        path: repo_str.clone(),
        last_build: existing.and_then(|r| r.last_build.clone()),
        last_test_pass: existing.and_then(|r| r.last_test_pass),
        last_push: existing.and_then(|r| r.last_push.clone()),
        error_count: existing.map(|r| r.error_count).unwrap_or(0),
        fix_count: existing.map(|r| r.fix_count).unwrap_or(0) + applied as u32,
    };
    state.upsert_repo(repo_state);

    let message = format!(
        "Applied {}/{} fixes ({} failed)",
        applied,
        fixes.len(),
        failed
    );
    let details = serde_json::json!({
        "applied": applied,
        "total_fixes": fixes.len(),
        "failed": failed,
        "fixes": fixes.iter().map(|f| &f.description).collect::<Vec<_>>(),
    });

    Ok(CommandResult::ok("fix", Some(repo_str), message).with_details(details))
}

/// Parse error output and return a list of auto-fixable issues.
pub fn parse_errors(errors: &str) -> Vec<AutoFix> {
    let mut fixes = Vec::new();

    for line in errors.lines() {
        // Missing derive: "the trait `Debug` is not implemented for `Foo`"
        if let Some(fix) = parse_missing_derive(line) {
            fixes.push(fix);
            continue;
        }

        // Missing derive: "`Foo` doesn't implement `std::fmt::Display`"
        if let Some(fix) = parse_missing_display(line) {
            fixes.push(fix);
            continue;
        }

        // Unused import: "unused import: `foo`"
        if let Some(fix) = parse_unused_import(line) {
            fixes.push(fix);
            continue;
        }

        // Missing import pattern: "cannot find type `Serialize` in scope"
        if let Some(fix) = parse_missing_type(line) {
            fixes.push(fix);
            continue;
        }

        // E0599: no method named `foo` found for struct `Bar`
        if let Some(fix) = parse_missing_method(line) {
            fixes.push(fix);
            continue;
        }
    }

    fixes
}

fn parse_missing_derive(line: &str) -> Option<AutoFix> {
    let re = regex::Regex::new(r"the trait `(\w+)` is not implemented for `(\w+)`").ok()?;
    let caps = re.captures(line)?;
    let trait_name = caps.get(1)?.as_str();
    // Only traits the standard library can derive.
    const DERIVABLE: [&str; 9] = [
        "Debug",
        "Clone",
        "Copy",
        "PartialEq",
        "Eq",
        "PartialOrd",
        "Ord",
        "Hash",
        "Default",
    ];
    if !DERIVABLE.contains(&trait_name) {
        return None;
    }
    let struct_name = caps.get(2)?.as_str();

    // Extract file from line prefix: "src/foo.rs:10:5"
    let file = extract_file(line).unwrap_or_else(|| "src/lib.rs".to_string());

    Some(AutoFix {
        description: format!("Add #[derive({})] to {}", trait_name, struct_name),
        file,
        action: FixAction::AddDerive {
            derive: trait_name.to_string(),
            struct_name: struct_name.to_string(),
        },
    })
}

fn parse_missing_display(line: &str) -> Option<AutoFix> {
    if line.contains("doesn't implement") && line.contains("std::fmt::Display") {
        let re = regex::Regex::new(r"`(\w+)` doesn't implement").ok()?;
        let caps = re.captures(line)?;
        let struct_name = caps.get(1)?.as_str();
        let file = extract_file(line).unwrap_or_else(|| "src/lib.rs".to_string());
        // NOTE: `#[derive(Display)]` is not part of std, so we deliberately do
        // NOT emit an AddDerive action here (applying it would produce code
        // that no longer compiles). Surface it as a manual-fix hint instead.
        Some(AutoFix {
            description: format!(
                "Manually impl std::fmt::Display for {} (not derivable in std)",
                struct_name
            ),
            file: file.clone(),
            action: FixAction::FixType {
                file,
                old: String::new(),
                new: format!("// TODO: impl std::fmt::Display for {}", struct_name),
            },
        })
    } else {
        None
    }
}

fn parse_unused_import(line: &str) -> Option<AutoFix> {
    if line.contains("unused import:") {
        let file = extract_file(line).unwrap_or_else(|| "src/lib.rs".to_string());
        Some(AutoFix {
            description: format!("Remove unused import in {}", file),
            file: file.clone(),
            action: FixAction::AddImport {
                path: "// remove unused".to_string(),
                file,
            },
        })
    } else {
        None
    }
}

fn parse_missing_type(line: &str) -> Option<AutoFix> {
    let re = regex::Regex::new(r"cannot find (?:type|function|module) `(\w+)` in scope").ok()?;
    let caps = re.captures(line)?;
    let type_name = caps.get(1)?.as_str();
    let file = extract_file(line).unwrap_or_else(|| "src/lib.rs".to_string());

    // Suggest common imports
    let import = match type_name {
        "Serialize" | "Deserialize" => format!("use serde::{{{}}};", type_name),
        "Result" => "use anyhow::Result;".to_string(),
        "Command" => "use std::process::Command;".to_string(),
        "Path" => "use std::path::Path;".to_string(),
        "PathBuf" => "use std::path::PathBuf;".to_string(),
        _ => format!("// TODO: add import for {}", type_name),
    };

    Some(AutoFix {
        description: format!("Add import for {}", type_name),
        file: file.clone(),
        action: FixAction::AddImport { path: import, file },
    })
}

fn parse_missing_method(line: &str) -> Option<AutoFix> {
    let re = regex::Regex::new(r"no method named `(\w+)` found").ok()?;
    let caps = re.captures(line)?;
    let method = caps.get(1)?.as_str();
    let file = extract_file(line).unwrap_or_else(|| "src/lib.rs".to_string());
    Some(AutoFix {
        description: format!(
            "Missing method '{}' — may need import or trait impl",
            method
        ),
        file: file.clone(),
        action: FixAction::FixType {
            file,
            old: String::new(),
            new: format!("// TODO: implement or import method '{}'", method),
        },
    })
}

fn extract_file(line: &str) -> Option<String> {
    // Try to extract file path from start of line: "src/foo.rs:10:5: error"
    let re = regex::Regex::new(r"^([^\s:]+\.rs)").ok()?;
    let caps = re.captures(line)?;
    Some(caps.get(1)?.as_str().to_string())
}

/// Apply a single fix. Returns Ok(true) if applied, Ok(false) if not applicable.
fn apply_fix(repo_path: &Path, fix: &AutoFix) -> Result<bool> {
    let file_path = repo_path.join(&fix.file);
    if !file_path.exists() {
        return Ok(false);
    }
    // The file name comes from compiler output: never write outside the repo.
    if !std::fs::canonicalize(&file_path)?.starts_with(std::fs::canonicalize(repo_path)?) {
        anyhow::bail!("{} is outside the repo", fix.file);
    }

    let content = std::fs::read_to_string(&file_path)?;

    match &fix.action {
        FixAction::AddDerive {
            derive,
            struct_name,
        } => {
            // Find the struct definition and add derive
            let new_content = add_derive_to_struct(&content, derive, struct_name)?;
            if new_content != content {
                std::fs::write(&file_path, new_content)?;
                Ok(true)
            } else {
                Ok(false)
            }
        }
        FixAction::AddImport { path, .. } => {
            if path.starts_with("//") {
                // This is a TODO, skip
                return Ok(false);
            }
            // Add import at the top of the file (after existing use statements)
            let new_content = add_import(&content, path);
            if new_content != content {
                std::fs::write(&file_path, new_content)?;
                Ok(true)
            } else {
                Ok(false)
            }
        }
        FixAction::FixType { .. } => {
            // Type fixes require manual intervention
            Ok(false)
        }
    }
}

fn add_derive_to_struct(content: &str, derive: &str, struct_name: &str) -> Result<String> {
    let trailing_newline = content.ends_with('\n');
    let body = if trailing_newline {
        &content[..content.len() - 1]
    } else {
        content
    };
    let mut lines: Vec<String> = body.lines().map(|s| s.to_string()).collect();

    for i in 0..lines.len() {
        if !is_struct_def(&lines[i], struct_name) {
            continue;
        }
        // Found the struct definition. Look at the previous line for an
        // existing derive attribute and extend it; otherwise insert a new one.
        let above = (0..i)
            .rev()
            .take_while(|&j| {
                let t = lines[j].trim_start();
                t.starts_with("#[") || t.starts_with("//")
            })
            .find(|&j| lines[j].trim_start().starts_with("#[derive("));
        if let Some(j) = above {
            let prev = lines[j].clone();
            if let Some(derive_start) = prev.find("#[derive(") {
                // Close of the derive attribute on this line ("")]"").
                if let Some(rel) = prev[derive_start..].find(")]") {
                    let close = derive_start + rel;
                    let inner_start = derive_start + "#[derive(".len();
                    let inner = &prev[inner_start..close];
                    let existing: Vec<&str> = inner
                        .split(',')
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty())
                        .collect();
                    if existing.contains(&derive) {
                        // Already derived; return unchanged so apply_fix no-ops.
                        return Ok(content.to_string());
                    }
                    let mut new_prev = prev.clone();
                    new_prev.insert_str(close, &format!(", {}", derive));
                    lines[j] = new_prev;
                    return Ok(join_lines(&lines, trailing_newline));
                }
            }
            // A derive list split over lines: leave it for a person.
            return Ok(content.to_string());
        }
        lines.insert(i, format!("#[derive({})]", derive));
        return Ok(join_lines(&lines, trailing_newline));
    }

    // Struct not found: leave the file untouched so apply_fix reports no-op.
    Ok(content.to_string())
}

/// Recognize a struct definition line for the given name.
///
/// Avoids matching the name inside comments, strings, or unrelated tokens by
/// anchoring on an optional visibility qualifier followed by `struct`.
fn is_struct_def(line: &str, name: &str) -> bool {
    let pattern = format!(
        r"^\s*(?:pub(?:\((?:crate|super|in\s+[^)]+)\))?\s+)?struct\s+{}\b",
        regex::escape(name)
    );
    regex::Regex::new(&pattern)
        .ok()
        .and_then(|re| re.find(line))
        .is_some()
}

fn join_lines(lines: &[String], trailing_newline: bool) -> String {
    let mut s = lines.join("\n");
    if trailing_newline {
        s.push('\n');
    }
    s
}

fn add_import(content: &str, import: &str) -> String {
    let trailing_newline = content.ends_with('\n');
    let body = if trailing_newline {
        &content[..content.len() - 1]
    } else {
        content
    };
    let mut lines: Vec<String> = body.lines().map(|s| s.to_string()).collect();

    // Preferred: insert right after the last top-level `use` statement.
    let mut last_use: Option<usize> = None;
    for (i, line) in lines.iter().enumerate() {
        if line.starts_with("use ") {
            last_use = Some(i + 1);
        }
    }

    let insert_at = if let Some(idx) = last_use {
        idx
    } else {
        // No existing use statements: insert after leading inner-doc lines
        // (`//!`) and inner attributes (`#![...]`) so we don't split them off.
        let mut idx = 0;
        for line in lines.iter() {
            let t = line.trim_start();
            if t.starts_with("//!") || t.starts_with("#![") {
                idx += 1;
            } else {
                break;
            }
        }
        idx
    };

    if insert_at > lines.len() {
        return content.to_string();
    }
    lines.insert(insert_at, import.to_string());
    join_lines(&lines, trailing_newline)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_missing_derive_error() {
        let errors = "error[E0277]: `Foo` doesn't implement `Debug`\nsrc/lib.rs:10:5: the trait `Debug` is not implemented for `Foo`";
        let fixes = parse_errors(errors);
        assert!(!fixes.is_empty());
        assert!(fixes[0].description.contains("Debug"));
    }

    #[test]
    fn test_parse_missing_type_error() {
        let errors = "error[E0412]: cannot find type `Serialize` in scope\nsrc/lib.rs:5:10";
        let fixes = parse_errors(errors);
        assert!(!fixes.is_empty());
        assert!(fixes[0].description.contains("Serialize"));
    }

    #[test]
    fn test_parse_unused_import() {
        let errors = "warning: unused import: `foo`\nsrc/lib.rs:1:5";
        let fixes = parse_errors(errors);
        assert!(!fixes.is_empty());
    }

    #[test]
    fn test_parse_no_errors() {
        let fixes = parse_errors("Compiling foo v0.1.0\nFinished dev [unoptimized + debuginfo]");
        assert!(fixes.is_empty());
    }

    #[test]
    fn test_parse_missing_display_is_manual_not_derive() {
        // `#[derive(Display)]` is not part of std, so the auto-fixer must not
        // emit an AddDerive action (applying it would break the build). It
        // should surface a manual-fix hint instead.
        let errors = "error[E0277]: `Foo` doesn't implement `std::fmt::Display`";
        let fixes = parse_errors(errors);
        assert_eq!(fixes.len(), 1);
        assert!(fixes[0].description.contains("Manually"));
        assert!(
            matches!(fixes[0].action, FixAction::FixType { .. }),
            "Display must be a manual FixType, not an AddDerive"
        );
    }

    #[test]
    fn test_add_import_basic() {
        let content = "use std::io;\n\nfn main() {}\n";
        let result = add_import(content, "use anyhow::Result;");
        assert!(result.contains("use anyhow::Result;"));
        // Should be after existing use
        let io_pos = result.find("use std::io;").unwrap();
        let result_pos = result.find("use anyhow::Result;").unwrap();
        assert!(result_pos > io_pos);
    }

    #[test]
    fn test_extract_file() {
        assert_eq!(
            extract_file("src/lib.rs:10:5: error"),
            Some("src/lib.rs".into())
        );
        assert_eq!(extract_file("no file here"), None);
    }

    #[test]
    fn test_add_derive_new() {
        let content = "pub struct Foo {\n    x: i32,\n}\n";
        let result = add_derive_to_struct(content, "Debug", "Foo").unwrap();
        assert!(result.contains("#[derive(Debug)]"));
        // The derive must appear directly above the struct, not duplicate it.
        assert_eq!(
            result,
            "#[derive(Debug)]\npub struct Foo {\n    x: i32,\n}\n"
        );
    }

    #[test]
    fn test_add_derive_to_existing_derive() {
        // Regression: the previous implementation appended a mangled
        // `#[derive(Debug, Clone)])` (note the stray paren) and left the
        // original derive line in place, producing code that would not compile.
        let content = "#[derive(Debug)]\npub struct Foo {\n    x: i32,\n}\n";
        let result = add_derive_to_struct(content, "Clone", "Foo").unwrap();
        assert_eq!(
            result,
            "#[derive(Debug, Clone)]\npub struct Foo {\n    x: i32,\n}\n"
        );
        // No stray parens, exactly one derive attribute.
        assert_eq!(result.matches("#[derive(").count(), 1);
        assert!(
            !result.contains(")])"),
            "no trailing ')' after the attribute"
        );
    }

    #[test]
    fn test_add_derive_already_present_is_noop() {
        let content = "#[derive(Debug)]\npub struct Foo {\n    x: i32,\n}\n";
        let result = add_derive_to_struct(content, "Debug", "Foo").unwrap();
        assert_eq!(
            result, content,
            "re-adding an existing derive must be a no-op"
        );
    }

    #[test]
    fn test_add_derive_struct_not_found_is_noop() {
        let content = "pub struct Bar {\n    x: i32,\n}\n";
        let result = add_derive_to_struct(content, "Debug", "Foo").unwrap();
        assert_eq!(result, content);
    }

    #[test]
    fn test_add_derive_does_not_match_comments() {
        // A comment mentioning "struct Foo" must not trigger a derive insert.
        let content = "// here we discuss struct Foo\npub struct Bar {\n    x: i32,\n}\n";
        let result = add_derive_to_struct(content, "Debug", "Foo").unwrap();
        assert_eq!(result, content);
    }

    #[test]
    fn test_add_derive_no_trailing_newline_preserved() {
        let content = "pub struct Foo {\n    x: i32,\n}";
        let result = add_derive_to_struct(content, "Debug", "Foo").unwrap();
        assert!(!result.ends_with('\n'));
        assert!(result.contains("#[derive(Debug)]"));
    }

    #[test]
    fn test_add_import_with_no_existing_use() {
        // Regression: previously the import was silently dropped when the file
        // had no top-level `use` statements (last_use stayed 0 and the
        // `i + 1 == last_use` branch was never taken).
        let content = "fn main() {\n    println!(\"hi\");\n}\n";
        let result = add_import(content, "use anyhow::Result;");
        assert!(
            result.contains("use anyhow::Result;"),
            "import must be inserted even with no existing use statements"
        );
        // Import should precede the function body.
        let import_pos = result.find("use anyhow::Result;").unwrap();
        let fn_pos = result.find("fn main()").unwrap();
        assert!(import_pos < fn_pos);
    }

    #[test]
    fn test_add_import_preserves_trailing_newline() {
        let content = "use std::io;\nfn main() {}\n";
        let result = add_import(content, "use anyhow::Result;");
        assert!(result.ends_with('\n'));
    }

    #[test]
    fn test_add_import_after_leading_docs() {
        // With no `use` statements, insertion should still happen, after any
        // leading inner doc comments so they remain valid.
        let content = "//! crate docs\n//! more\nfn main() {}\n";
        let result = add_import(content, "use anyhow::Result;");
        let docs_pos = result.find("//! more").unwrap();
        let import_pos = result.find("use anyhow::Result;").unwrap();
        let fn_pos = result.find("fn main()").unwrap();
        assert!(docs_pos < import_pos);
        assert!(import_pos < fn_pos);
    }
}
