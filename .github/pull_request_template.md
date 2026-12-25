## What and why

<!-- What changes? Why is it needed? Link the issue if there is one. -->

## Checklist

- [ ] `cargo fmt --all --check` passes
- [ ] `cargo clippy --all-targets -- -D warnings` passes
- [ ] `cargo test --all-targets` passes
- [ ] A test covers the change (a bug fix has a test that failed before it)
- [ ] User-facing flags, config keys and docs are updated
- [ ] Defaults stay polite and safe (robots.txt, per-origin delay, SSRF blocking,
      CSV formula escaping)

## Notes for reviewers

<!-- Trade-offs, follow-up work, or a behaviour change to look at closely. -->
