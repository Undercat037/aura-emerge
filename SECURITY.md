# Security policy

## Supported versions

Only the latest release and the current `main` branch receive security fixes.

## Reporting a vulnerability

Please report vulnerabilities privately, not in a public issue or pull request:

1. Open the **Security** tab of this repository.
2. Choose **Report a vulnerability** (GitHub private vulnerability reporting).

Please include:

- the version (`emerge --version`)
- what an attacker can do and what they need to be able to do it (an untrusted PKGBUILD, a local user, a malicious mirror, and so on)
- steps or a minimal example that reproduce it
- a suggested fix, if you have one

Areas where reports are especially useful: the root helper (`src/helper/`), the privilege drop (`src/privdrop.rs`), the build sandbox (`src/sandbox.rs`) and the PKGBUILD scanner (`src/security.rs`, `src/bash_ast.rs`).

## What to expect

You will get a reply in the report thread, and a fix is released before the details are published. Please give a reasonable time to fix the issue before disclosing it elsewhere.
