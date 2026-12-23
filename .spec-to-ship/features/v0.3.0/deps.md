# v0.3.0 dependency review

Compared e881f6e with 3e64c89 using parsed Cargo.lock package entries.
All 154 external entries match, including checksums, sources and dependencies.
Only the 14 local package versions changed. Offline Cargo metadata resolved.
The packaging workflow changed version strings only.

The GNOME editor uses Zenity and GNOME Terminal. Plasma uses KDialog and
Konsole. Package recipes suggest these tools so an X11 user can skip them.
The external editor uses the daemon's environment. A missing dialog program
prevents that action and sends a diagnostic to the daemon log.

Local dependency usage checks passed in disposable Debian. The security task
skipped cargo-deny, cargo-audit and zizmor because those tools were unavailable
locally. Require all three on the actual release revision. The successful
[base security run](https://github.com/accolver/aerogrid/actions/runs/51397294936)
covers 3e64c89 only.

## Follow-up through 9616aca

The Rust dependency graph is unchanged. In disposable Debian, cargo-machete,
`cargo deny --locked check` and `cargo audit` passed. Audit reported three
unmaintained D-Bus dependencies tracked in
[#329](https://github.com/accolver/aerogrid/issues/329).

All 21 checkout steps pin the same verified v7.0.1 commit with Node 24.
The GNOME workflow now installs ESLint 10.17.0 using npm ci with lifecycle
scripts disabled. All 77 packages in the development-only lockfile have
SHA-512 integrity entries. A clean install, npm audit and bridge lint passed.

## Pushed candidate 223867b

The Cargo lockfile matches e881f6e. The [hosted security run](https://github.com/accolver/aerogrid/actions/runs/51414061645)
passed all seven jobs, including the dependency checks, Gitleaks, zizmor,
Opengrep, Linux peer credentials and three CodeQL jobs. Local
`cargo xtask security` passed built-in checks, Semgrep and Gitleaks.
The hosted run covers the locally unavailable cargo-deny, cargo-audit and
zizmor checks. Retain the Wayland maintenance follow-up in #329.
