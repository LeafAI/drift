# Contributing to Drift

## Getting Started

```bash
git clone https://github.com/LeafAI/drift.git
cd drift
cargo build
cargo test --workspace
```

## Development Workflow

1. Create a feature branch: `git checkout -b feat/my-feature`
2. Write tests first (TDD)
3. Implement the feature
4. Run `cargo test --workspace` and `cargo clippy --workspace`
5. Run `cargo fmt --all` to format
6. Commit with [conventional commits](https://www.conventionalcommits.org/)

## Code Style

- Rust edition 2024
- `rustfmt.toml` at the workspace root defines formatting rules
- Functions under 50 lines, files under 800 lines
- Prefer immutability and new objects over mutation
- Use `thiserror` for error types

## Testing

- Minimum 80% test coverage
- Unit tests in `#[cfg(test)] mod tests` blocks
- Use `cargo test --workspace` to run all tests

## Commit Messages

```
feat: add loop termination confirmation flow
fix: resolve memory deduplication race condition
refactor: extract provider factory into separate module
docs: update README with configuration examples
test: add session manager concurrency tests
```

## License

By contributing, you agree that your contributions will be licensed under the MIT License.
