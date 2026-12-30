# AGENTS.md

This file provides guidance to the AI agent when working with code in this repository.

## Project

`tm` is a Linux-only terminal session manager compiled into a single Rust binary depending only on `libc` and `unicode-width`. The client re-execs itself with `--daemon` to start the background daemon; all session state lives there. See `README.md` (Chinese) for usage and architecture.

## Verification

There are no automated tests. After changes:

1. `cargo build --release`
2. `cargo clippy`
3. `cargo fmt`
4. Manually exercise `tm` in a real terminal — the client refuses to run outside a TTY. Testing instance isolation requires `ALACRITTY_WINDOW_ID` (or `TM_INSTANCE`) set.

## Conventions

- Do not add new crates. Keep dependencies limited to `libc` and `unicode-width`; use raw `libc` poll loops and hand-rolled FFI instead.
- User-facing strings, UI text, and error/log messages are written in Chinese. Keep new ones in Chinese.
- Commit messages: English imperative mood, no type prefix (e.g. `Add tm new to open a fresh session`).
