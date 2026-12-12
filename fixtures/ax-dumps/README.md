# Sanitized macOS Accessibility (`AXUIElement`) Dump Corpus

This directory contains **137 sanitized real-world macOS Accessibility dump fixtures** used as the L2 offline regression corpus for `aero-classify::macos` (`TDD.md §7.3, §12.1 L2`, `AGENTS.md §2.2`).

## Provenance & License

Derived from the `axDumps/` corpus of [`nikitabobko/AeroSpace`](https://github.com/nikitabobko/AeroSpace) at baseline commit `a35cf19` (MIT License, Copyright (c) 2023 Nikita Bobko).

## Sanitization Policy

Each fixture retains every Accessibility, `NSRunningApplication`, and `CGWindowListCopyWindowInfo` (`kCGWindowLayer`) attribute consulted by the 5-stage macOS window classifier while scrubbing non-semantic PII and bulky subtrees:
- Non-empty `AXTitle` values other than the semantically significant literal `"Window"` (used to filter macOS's purple screen-share pill indicator) are redacted to `"<redacted>"`.
- Random UUIDs inside `AXIdentifier` strings are neutralized to `00000000-0000-0000-0000-000000000001`.
- Local filesystem paths, executable URLs, `AXDocument` URLs, `AXSections`, and user-specific `on-window-detected` configs are omitted.
- Every fixture records both upstream oracle expectations (`expected_window_type` and `expected_is_dialog_heuristic`) so `cargo test -p aero-classify` verifies 100% behavioral parity across Linux, macOS, and Windows CI without requiring macOS FFI.
