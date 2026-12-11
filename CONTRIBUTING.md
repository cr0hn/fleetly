# Contributing

Issues and pull requests are welcome. For anything bigger than a small fix, open an issue first.

## Before you push

```sh
make check   # fmt, clippy -D warnings, tests, cargo deny, cargo audit, OMP bridge unit tests
make kani    # model checking of the pure rules (needs: cargo install --locked kani-verifier && cargo kani setup)
```

`make check` also runs as the pre-commit hook in `.githooks/` (`git config core.hooksPath .githooks`).
It needs `cargo-deny`, `cargo-audit` and `bun`.

## Rules

- Every change comes with unit tests and an integration test that goes through the real wiring
  (for the API: the real route, with real authentication).
- A red test is never deleted or skipped. Fix the test or the product, depending on the trace.
- Commits follow Conventional Commits (`feat:`, `fix:`, `docs:`, `test:`, `chore:`). There is no
  CHANGELOG file; the history is the changelog.
- Code, comments and docs are in English. No emojis.
- Never put message text or tokens in logs, errors or process arguments.

## Tests against real harnesses

Tests that start a real Claude Code, Codex or OMP spend your model quota. They never run in
`make check`:

```sh
cargo test --test claude_tui -- --ignored --test-threads=1   # needs claude and tmux
FLEETLY_REAL_CODEX=1 cargo test --test codex_real            # needs codex
(cd bridges/omp && bun run test:integration)                 # needs omp
```

They use sessions created for the test in a private temporary directory, with synthetic prompts.
They must never touch your real sessions. Run them only when you accept the cost.

## License

By contributing you agree that your work is licensed under `MIT OR Apache-2.0`, like the project.
