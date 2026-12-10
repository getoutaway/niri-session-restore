# Contributing

Issues and pull requests are welcome. This is a volunteer project; reviews are
best-effort and no support or response-time guarantee is provided.

## Before opening a pull request

1. Build and test with locked dependencies:

   ```sh
   cargo test --locked
   sh tools/check-release.sh
   ```

2. Keep changes focused. Update README, documentation, and tests when behavior
   changes.
3. Do not include secrets, personal data, `session.json`, or hook logs. Use
   synthetic examples in issues and tests.

## Scope

The target is niri 26.04 on Linux. Other niri versions are untested; include the
exact niri and Rust versions when reporting a problem.

Bug reports and feature requests use the GitHub issue templates. Report
vulnerabilities according to [SECURITY.md](SECURITY.md).
