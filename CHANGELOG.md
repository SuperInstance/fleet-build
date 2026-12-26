# Changelog

## 0.2.0

- `push` commits only the files you name (no `git add -A`). The library `push::run` takes the file list.
- The secret scan also covers commits not yet pushed.
- `clean` touches only Rust projects in ~/repos; `--deep` removes only lockfiles git ignores.
- Repo arguments with `.`, `..` or nothing are refused. `batch --jobs 0` is an error, not a panic.
- `fix` derives only traits the standard library can derive, finds an existing derive above other attributes, and writes only inside the repo.
- `batch` and `clean` report failure in the exit code.
