# Vendored code

This is the published `vte` crate with local patches. The workspace uses it
in place of the crates.io release through `[patch.crates-io]` in the root
`Cargo.toml`; `alacritty_terminal` (also vendored) depends on it. A `vte`
release newer than 0.15.0 required anywhere in the graph would bypass the
patch, so upstream fixes have to be ported by hand.

## Source

- Repository: vte (`https://github.com/alacritty/vte`), Apache-2.0 or MIT
  license
- Crate: `vte` 0.15.0 from crates.io, published from commit
  `3b3da71c34cc1256c7e20981cf03f8eb95e08ffc`

## Files

`src/`, `Cargo.toml`, `LICENSE-APACHE`, `LICENSE-MIT` and `README.md` are
the published crate's. Not copied: `tests/`, `examples/`, `CHANGELOG.md`,
`Cargo.toml.orig` and the published `Cargo.lock`; the workspace's
`Cargo.lock` pins the dependencies.

## Local changes

- `src/ansi.rs`: `Handler::unhandled_osc` receives every OSC sequence the
  `ansi` processor doesn't handle itself, with its parameters and whether a
  BEL terminated it, and `Handler::cell_size_pixels` receives `CSI 16 t`.
  Both default to doing nothing. The PTY shim needs them to read OSC 7, 9,
  777 and 133 and to answer cell size queries without parsing the output a
  second time.
- `src/ansi.rs`: `Processor::dispatched` counts the characters and
  sequences handed to the handler, leaving out a sequence that only begins
  a synchronized update. The PTY shim takes a new screen revision only when
  output reached the terminal: a read can end one synchronized update and
  begin the next, which applies the first without ending the timeout, or
  only begin one, which changes nothing.
- `src/lib.rs`: with the `std` feature, an OSC sequence buffers at most
  2 MiB (`MAX_OSC_RAW_STD`); a longer one is dropped whole when it ends
  instead of growing the buffer without limit, and the buffer shrinks back
  after it. Upstream bounds it only without `std`.
- `src/lib.rs`, `src/ansi.rs`: `Parser::ground_dispatch` batches contiguous
  runs of printable ASCII (`0x20..=0x7E`) of length >= 2 into
  `Perform::print_str` -> `Handler::input_str` (defaulting to per-char
  `print`/`input`), avoiding per-byte dispatch overhead on plain text.
- `Cargo.toml` drops the `[[example]]` target, whose source isn't copied.

Each modified file carries a "Modified for chasm" comment, which the
Apache-2.0 license of `ansi.rs` requires; a file changed later gets one too.

Files here are committed without the pre-commit hook (`--no-verify`) so
they keep upstream formatting.
