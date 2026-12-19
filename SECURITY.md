# Security

Security fixes are made against the latest release. Older 0.x releases may not
receive patches.

Both the loadable and static libraries use the application's SQLite engine.
Keep that engine patched separately. For
[RUSTSEC-2026-0459](https://rustsec.org/advisories/RUSTSEC-2026-0459.html),
use SQLite 3.54.0 or newer, or a vendor build with the fix, when opening
databases and WAL files from untrusted sources. The extension builds
without the `bundled` feature of `libsqlite3-sys`. The project excludes
this one advisory in `.cargo/audit.toml`. The smoke suite checks the
resolved features and fails if bundled SQLite is enabled.

Report a suspected vulnerability through
[GitHub private vulnerability reporting](https://github.com/bryanhelmig/turbovec-sqlite/security/advisories/new).
Do not open a public issue for an undisclosed vulnerability.

Include the extension version, SQLite version, host platform, impact, and a
minimal reproducer when possible. Never include production credentials or
private data.
