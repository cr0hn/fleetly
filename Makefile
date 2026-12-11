.PHONY: e2e check fmt clippy test deny audit omp-test omp-typecheck kani

check: fmt clippy test deny audit omp-test omp-typecheck

fmt:
	cargo fmt --all --check

clippy:
	cargo clippy --all-targets -- -D warnings

test:
	cargo test

deny:
	cargo deny check

audit:
	cargo audit

omp-test:
	cd bridges/omp && bun test test/unit

omp-typecheck:
	cd bridges/omp && bun install --frozen-lockfile && bunx tsc --noEmit

# Model checking of the pure rules (src/store/rules.rs, src/domain.rs); needs `cargo install --locked kani-verifier && cargo kani setup`.
kani:
	cargo kani

# End-to-end through the real server and real Claude Code, Codex and OMP TUIs in tmux, with a scripted
# fake model per TUI (zero quota). Needs tmux, claude, codex and omp on PATH. Not part of `make check`.
e2e:
	cargo test --test e2e_directions --test e2e_resilience -- --ignored --test-threads=4
