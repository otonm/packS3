# Instructions for agents

## Build with Docker

Build, test and lint only in Docker. Do not install Rust, Cargo or other build tools on the host, and do not run `cargo` there.

Run this from the root of the repository, with the Rust version of `rust-toolchain.toml`. If the Docker socket is not accessible, use `sudo docker`.

```sh
docker run --rm --cap-drop ALL -v "$PWD":/src:ro -w /src \
    -v packs3-target:/target -v packs3-cargo:/usr/local/cargo/registry -e CARGO_TARGET_DIR=/target \
    rust:1.100.1-slim-trixie cargo test --workspace --locked
```

- Replace the `cargo test` part for other commands. For `cargo fmt` and `cargo clippy`, first run `rustup component add rustfmt clippy` in the same container.
- Keep `--cap-drop ALL`. With all rights of root, a test about missing permissions fails.
- The source is mounted read-only. Leave out `:ro` only for commands that have to change it, such as `cargo update`.
- `./unraid/test` builds the release image and tests it. Run it too before a change is finished.
- Remove what you no longer need: `docker volume rm packs3-target packs3-cargo`.
