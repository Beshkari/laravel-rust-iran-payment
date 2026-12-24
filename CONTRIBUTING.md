# Contributing

Use the repository's Rust 1.99.0 toolchain. PowerShell 7, Cargo Audit, and Docker or a dedicated PostgreSQL test database are required for full local validation.

```powershell
pwsh -File scripts/validate.ps1
```

Use `-Offline` for cached Cargo builds and an isolated test database URL with `-PostgresUrl` when you are supplying PostgreSQL. Dependency security validation still uses the live advisory and registry checks. See the [README](README.md#local-validation) for arguments and prerequisites.

- Use deterministic fixtures and synthetic account IDs. Run checkout examples locally with no merchant credentials.
- Add tests for changed payment behavior, including the uncertain-result path and repeat behavior whenever an operation can affect funds.
- Keep intentional state changes and their journal entries atomic. Treat browser callbacks and read-only inquiry as untrusted payment signals.
- When changing a gateway contract, cite current authoritative merchant documentation. Record unsupported operations and uncertain interpretations in the README.
- Describe the behavior change and local validation in your pull request. Discuss a schema migration or public API change before proposing broad changes.
- Keep validation local. The historical workflow file belongs in the archive.

Report vulnerabilities through the private channels in the [security policy](SECURITY.md).
