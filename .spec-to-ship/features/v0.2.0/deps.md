# Dependency review

Cargo.lock changes only the versions of the 14 workspace packages.
No external packages, checksums, features or dependency edges changed.
`cargo metadata --offline --format-version 1` resolved successfully.
The workflow reuses the pinned upload action from desktop validation.
No additional software was installed. See the [tool gaps](test-report.md).
