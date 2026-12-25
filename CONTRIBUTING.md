# Contributing

## Set up

Use a stable Rust toolchain (1.85 or newer). Then:

```sh
cargo build
cargo test
```

The integration tests use local mock servers and need no network access.

## Before you open a pull request

Run the same checks as CI:

```sh
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```

## Guidelines

- Keep the default behaviour polite: one descriptive `User-Agent`, a minimum
  delay per origin, and `robots.txt` respected.
- Never weaken the network policy or the formula escaping to make a test pass.
- Add a test for every behaviour change. A bug fix needs a test that fails
  before the fix.
- Explain *why* in comments, not *what*. Keep doc comments on public items.
- One logical change per commit. Describe the reason in the commit message.
- Do not commit crawl outputs, checkpoints or secrets; `out/` is ignored.

## Adding a config option

1. Add the field to the matching struct in `src/config.rs` and its default.
2. Validate it in `validate_http` / `validate_crawl`.
3. Add a CLI flag, map it in `Cli::apply`, and document the flag in
   `--help` and the README.
4. Add it to `examples/scraper.toml` only if the example needs it.
5. Test the default, a valid value and an invalid value.

## Reporting a bug

Include the command line, the config file (redact secrets), the tool version
(`rust-scraper --version`), the platform, and the relevant stderr log (`-vv`).
