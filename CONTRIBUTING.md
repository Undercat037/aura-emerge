# Contributing to aura-emerge

Pull requests are welcome, thank you.

## Pull requests

- Target the `main` branch, dev in `nickname/dev`.
- One PR per major change. Minor fixes can be grouped into a single PR.
- Commit message format: `<gen>.<release>.<patch> TYPE: message`.
  - `gen`: architecture era (currently `3`).
  - `release`: stable release number. (no beta)
  - `patch`: unstable/incremental build number.
  - `TYPE`: `FIX` or `UPDATE` (e.g., `3.0.43 UPDATE: added CONTRIBUTING.md, SECURITY.md. --debug, --log updated, and fixes`).
- For anything that changes documented behaviour (a flag, a default, a prompt), open an issue first so the direction is agreed before you write code.
- Keep the style of the surrounding code.

## Keeping your branch up to date

```bash
git fetch origin
git rebase origin/main
git push origin nickname/dev --force-with-lease
```

## Build and test

```bash
cargo build
cargo test --release
make test            # the same, plus `cargo deny`
```

Use `--release` for the tests. A plain debug `cargo test` aborts in `alpm` 5.0.2 (a misaligned pointer in `unions.rs`); CI runs the release profile too.

Tests that touch libalpm run against a throwaway root in a temporary directory, never against the live system. Please add a test for new behaviour where one is practical. For what unit tests cannot reach (the root helper, the sandbox, real transactions), say in the PR how you tried it.

## Documentation

When a change alters behaviour or an option, update `README.MD`, `RU-README.MD` and `UA-README.MD`. If you cannot translate, update the English one and say so in the PR.

## Security-sensitive code

`src/helper/`, `src/privdrop.rs` and `src/sandbox.rs` run as root or guard against untrusted PKGBUILDs. Keep changes there small and explain the threat they address in the PR; they get a closer review.

## Security reports

Please report vulnerabilities privately through GitHub's "Report a vulnerability" (Security tab) or send mail to deltacatdeveloper@gmail.com, not in a public issue.
