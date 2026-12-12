# Contributing

Thanks for looking. This is a small project with one maintainer, so these rules are short.

## Before you write code

Open an issue first for anything bigger than a small fix. Say what you want to change and why. That
saves you work if the change does not fit.

Security problems do not go in issues. See `SECURITY.md`.

## Build and test

The code is a Rust workspace at the root of the repository, one crate for each job. Build and test one crate at a
time:

```sh
cargo test -p nk-cli
cargo clippy -p nk-cli --all-targets -- -D warnings
```

Do not build the whole workspace in one command. It is slow and uses a lot of memory. The tests use
fake agent programs and spend nothing. Run the tests and clippy for every crate you touched.

## Rules for code

- No `unwrap`, `expect` or `panic!` outside tests. Return `nk_core::Fault`.
- Write a doc comment in plain words on every public item.
- Name tests for what they prove, and make sure a new test fails without your change.
- `nk-core` holds the shared types and is changed rarely. Ask before you change it.
- Keep it small. Do not add settings or features nobody asked for.

## Sending a change

Send a pull request with a short description: what changed, why, and which tests you ran. One change
for each pull request. I may ask for changes, or say no. A no is not a judgment of your work.

By sending a change you agree that it is released under the MIT licence in `LICENSE`.
