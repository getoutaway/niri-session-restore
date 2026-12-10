# Security policy

## Supported versions

Only the current `main` branch is in scope. This is pre-1.0 software; older
commits and unmerged changes are not supported.

## Reporting a vulnerability

If the repository is public and GitHub private vulnerability reporting is
enabled, use **Report a vulnerability** on the repository's Security tab.

If private reporting is unavailable (for example, the repository is private or
the feature is disabled), open a minimal issue asking the maintainer for a
private channel. Do not include vulnerability details, secrets, tokens, logs,
`session.json`, personal paths, or other sensitive data in that issue.

After a private channel is provided, include:

- affected commit or version;
- niri and Rust versions;
- minimal reproduction steps;
- sanitized logs or a synthetic snapshot.

Do not publish vulnerability details or sensitive data before a fix is
available.
